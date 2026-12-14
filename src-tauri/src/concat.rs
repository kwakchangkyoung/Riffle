//! 이어 보기 문서(여러 파일을 순서대로 이어 붙인 가상 뷰)용 IPC와 위임 로직.
//!
//! 병합 문서(merge.rs)와 대칭이다: 파일을 실제로 합치지 않고 각 멤버
//! LogFile의 줄 범위를 누적해 하나의 가상 문서로 보여 준다. 전체 줄 번호를
//! 멤버 줄로 해석(resolve)한 뒤 각 멤버의 기존 코어 API에 위임한다.
//! 멤버가 수만 개가 될 수 있으므로 멤버 파일은 지연 소스(fd를 잡지 않음)로
//! 열고, fd는 코어 인덱싱 작업자 수에만 비례한다.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use riffle_core::{
    ConcatLine, ConcatMember, FilterSet, LogFile, MAX_CONCAT_MEMBERS, Matcher, RandomRead,
    TsContext, year_of_unix_secs,
};
use riffle_remote::{RemoteUri, S3Auth, S3Uri};
use serde::Serialize;
use tauri::Manager;
use tauri::ipc::Channel;

use crate::commands::{FullLine, LineDto, MAX_FULL_LINE_BYTES, SearchEvent};
use crate::overview::OverviewEvent;
use crate::state::{AppState, ConcatDoc, OverviewJob, SearchState};

/// 이어 보기 인덱싱 진행 이벤트 (병합의 IndexProgressDto와 대칭).
/// 바이트 진행률과 함께 완료 멤버 수와 현재 줄 수를 전달한다.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConcatProgressDto {
    /// 처리 바이트 합 (gz는 압축 읽기 바이트)
    pub processed_bytes: u64,
    /// 전체 바이트 합
    pub total_bytes: u64,
    /// 현재까지 확인된 전체 줄 수
    pub line_count: u64,
    /// 처리를 끝낸 멤버 수
    pub done_members: u64,
    /// 전체 멤버 수
    pub total_members: u64,
    /// 모든 멤버 처리 완료 여부
    pub done: bool,
    /// 인덱싱 실패 등 오류 메시지 (그 전까지 내용은 유효)
    pub error: Option<String>,
    /// 멤버별 확정 줄 수 (완료 이벤트에만 채운다 — 멤버 lineCount 갱신용)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub member_line_counts: Option<Vec<u64>>,
}

/// 이어 보기 멤버 한 개의 정보 DTO (ConcatInfo.members 항목)
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConcatMemberInfo {
    /// 멤버 파일 경로 또는 원격 URI
    pub path: String,
    /// 표시 이름 (마지막 경로 세그먼트)
    pub display_name: String,
    /// 크기 (gz는 압축 크기)
    pub size: u64,
    /// 줄 수 — 열기 직후 0, 인덱싱 완료 이벤트의 memberLineCounts로 갱신한다
    pub line_count: u64,
    /// 멤버의 시작 전체 줄 번호 — 앞 멤버가 모두 완료돼 누적 합이
    /// 확정된 경우에만 Some (멤버 패널의 이동 대상)
    pub start_line: Option<u64>,
}

/// open_concat 응답 DTO
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConcatInfo {
    /// 탭(파일) ID
    pub id: u32,
    /// 문서 종류 — 항상 "concat"
    pub kind: String,
    /// 식별 경로 (concat://<id>)
    pub path: String,
    /// 전체 크기 (멤버 size 합)
    pub total_size: u64,
    /// 멤버 목록 (열기 순서)
    pub members: Vec<ConcatMemberInfo>,
}

/// expand_glob_paths 응답 항목 DTO
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GlobPathDto {
    /// 일치한 파일 경로 (원래 패턴의 디렉터리 부분을 유지)
    pub path: String,
    /// 파일 크기 (바이트)
    pub size: u64,
}

/// 멤버 하나의 열기 결과 (ConcatDoc 조립 전 중간 단계)
struct OpenedConcatMember {
    member: ConcatMember,
    /// 크기 스냅샷 (gz는 압축 크기)
    size: u64,
    /// 열 때 잡은 원격 호스트 참조 (문서 수명 동안 유지, 실패 시 되돌린다)
    remote_hosts: Vec<String>,
}

/// ConcatLine 목록을 멤버별로 묶어 읽고 입력 순서대로 LineDto를 만든다.
/// positions[i]는 resolved[i]에 대응하는 전체 줄 번호다 (반환 dto.no에 기록).
/// 해석되지 않는 위치(확인 범위 밖)는 건너뛴다.
pub fn read_concat_lines(
    doc: &riffle_core::ConcatDoc,
    resolved: &[Option<ConcatLine>],
    positions: &[u64],
    matcher: Option<&Matcher>,
    filter: Option<&FilterSet>,
) -> Result<Vec<LineDto>, String> {
    let members = doc.members();
    let nmem = members.len();

    // 멤버별 줄 번호 목록 (전체 순서 유지 — 같은 멤버 안에서는 오름차순)
    let mut per_member: Vec<Vec<u64>> = vec![Vec::new(); nmem];
    for cl in resolved.iter().flatten() {
        per_member[cl.member as usize].push(cl.line);
    }
    // 멤버별로 한 번씩 읽는다. read_lines_at은 요청 순서대로 반환한다.
    let mut fetched: Vec<VecDeque<riffle_core::Line>> = Vec::with_capacity(nmem);
    for (m, lines) in per_member.iter().enumerate() {
        let lines = members[m]
            .read_lines_at(lines, matcher, filter)
            .map_err(|e| format!("이어 보기 멤버 {m} 줄 읽기 실패: {e}"))?;
        fetched.push(lines.into());
    }

    let mut out = Vec::with_capacity(resolved.len());
    for (i, cl) in resolved.iter().enumerate() {
        let Some(cl) = cl else { continue };
        let Some(line) = fetched[cl.member as usize].pop_front() else {
            return Err("이어 보기 멤버 줄 읽기 결과가 요청과 맞지 않습니다.".to_string());
        };
        let mut dto = LineDto::from(line);
        dto.no = positions[i];
        dto.source = Some(cl.member);
        dto.source_line = Some(cl.line);
        out.push(dto);
    }
    Ok(out)
}

/// 전체 줄 위치 목록(오름차순)을 해석해 멤버 줄 내용까지 읽어 반환한다.
pub fn read_concat_positions(
    doc: &riffle_core::ConcatDoc,
    positions: &[u64],
    matcher: Option<&Matcher>,
    filter: Option<&FilterSet>,
) -> Result<Vec<LineDto>, String> {
    let resolved = doc.resolve_many(positions);
    read_concat_lines(doc, &resolved, positions, matcher, filter)
}

/// 전체 위치 [start, end](양끝 포함)의 원문을 멤버에서 읽어 이어 붙인다.
/// 같은 멤버의 연속 구간은 read_text_range로 한 번에 읽어 랜덤 읽기 횟수를 줄인다.
/// 누적 크기가 max_bytes를 넘으면 Err.
pub fn read_concat_text_range(
    doc: &riffle_core::ConcatDoc,
    start: u64,
    end: u64,
    max_bytes: u64,
) -> Result<String, String> {
    if end < start {
        return Ok(String::new());
    }
    let resolved = doc.resolve(start, end - start + 1);
    let members = doc.members();
    let mut out = String::new();
    let mut i = 0usize;
    while i < resolved.len() {
        // 같은 멤버의 연속 구간(run)을 모은다
        let m = resolved[i].member as usize;
        let run_start = resolved[i].line;
        let mut run_end = run_start;
        while i + 1 < resolved.len()
            && resolved[i + 1].member as usize == m
            && resolved[i + 1].line == run_end + 1
        {
            i += 1;
            run_end = resolved[i].line;
        }
        let remaining = max_bytes.saturating_sub(out.len() as u64);
        if remaining == 0 {
            return Err(format!(
                "복사 범위가 최대 크기({} bytes)를 초과합니다.",
                max_bytes
            ));
        }
        let text = members[m]
            .read_text_range(run_start, run_end, remaining)
            .map_err(|e| format!("이어 보기 멤버 {m} 범위 읽기 실패: {e}"))?;
        out.push_str(&text);
        // 멤버 마지막 줄이 개행 없이 끝났으면 다음 run과 붙지 않게 보정한다
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        i += 1;
    }
    Ok(out)
}

/// 전체 위치 no의 원문 전체를 반환한다 (멤버로 위임).
pub fn get_concat_full_line(doc: &ConcatDoc, no: u64) -> Result<Option<FullLine>, String> {
    let resolved = doc.doc.resolve_many(&[no]);
    let Some(Some(cl)) = resolved.first() else {
        return Ok(None);
    };
    let file = &doc.doc.members()[cl.member as usize];
    // 16KB 이내 줄은 read_lines 결과로 바로 반환한다 (기존 get_full_line과 같은 규칙)
    let meta = file
        .read_lines(cl.line, 1, None, None)
        .map_err(|e| format!("이어 보기 멤버 줄 읽기 실패: {e}"))?;
    let Some(line) = meta.into_iter().next() else {
        return Ok(None);
    };
    if !line.truncated {
        return Ok(Some(FullLine {
            no,
            text: line.text,
            truncated: false,
            byte_len: line.byte_len,
        }));
    }
    let Some((text, truncated)) = file
        .read_full_line(cl.line, MAX_FULL_LINE_BYTES)
        .map_err(|e| e.to_string())?
    else {
        return Ok(None);
    };
    Ok(Some(FullLine {
        no,
        text,
        truncated,
        byte_len: line.byte_len,
    }))
}

/// 경로의 표시 이름(마지막 경로 세그먼트)을 반환한다.
/// 로컬 경로와 sftp://·s3:// URI 모두 '/'로 나눈 뒷부분을 쓴다.
fn display_name_of(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or(path);
    if name.is_empty() {
        path.to_string()
    } else {
        name.to_string()
    }
}

/// 원격 RandomRead 소스를 이어 보기 멤버로 변환한다.
/// gz이면 이름 있는 임시 파일에 해제해 지연 소스로 읽고, 아니면 원격
/// RandomRead 핸들을 그대로 보유한다 (fd가 아닌 프로토콜 핸들).
fn member_from_reader(
    reader: Arc<dyn RandomRead>,
    size: u64,
    path: &str,
) -> Result<ConcatMember, String> {
    let gz = riffle_core::is_gzip_reader(reader.as_ref())
        .map_err(|e| format!("원격 파일을 열 수 없습니다 ('{path}'): {e}"))?;
    if gz {
        let (file, source, temp_path) = riffle_core::open_gzip_remote_lazy(reader)
            .map_err(|e| format!("원격 gzip 파일을 열 수 없습니다 ('{path}'): {e}"))?;
        Ok(ConcatMember {
            file: Arc::new(file),
            gz_source: Some(source),
            temp_path: Some(temp_path),
            weight: size,
        })
    } else {
        let file = LogFile::open_remote(reader)
            .map_err(|e| format!("원격 파일을 열 수 없습니다 ('{path}'): {e}"))?;
        Ok(ConcatMember {
            file: Arc::new(file),
            gz_source: None,
            temp_path: None,
            weight: size,
        })
    }
}

/// 로컬 경로를 이어 보기 멤버로 연다.
/// 멤버 수가 수만 개가 될 수 있으므로 fd를 잡지 않는 지연 소스로 연다.
/// gz는 이름 있는 임시 파일에 해제한 뒤 지연 소스로 읽는다.
fn open_concat_local(path: &str) -> Result<OpenedConcatMember, String> {
    let file_path = Path::new(path);
    let gz = riffle_core::is_gzip(file_path)
        .map_err(|e| format!("파일을 열 수 없습니다 ('{path}'): {e}"))?;
    let (member, size) = if gz {
        let (file, source, temp_path) = riffle_core::open_gzip_lazy(file_path)
            .map_err(|e| format!("gzip 파일을 열 수 없습니다 ('{path}'): {e}"))?;
        // size는 디스크 실제 파일 크기(압축 크기)를 표시한다
        let size = std::fs::metadata(file_path).map(|m| m.len()).unwrap_or(0);
        (
            ConcatMember {
                file: Arc::new(file),
                gz_source: Some(source),
                temp_path: Some(temp_path),
                weight: size,
            },
            size,
        )
    } else {
        let file = LogFile::open_lazy(file_path)
            .map_err(|e| format!("파일을 열 수 없습니다 ('{path}'): {e}"))?;
        let size = file.source().len();
        (
            ConcatMember {
                file: Arc::new(file),
                gz_source: None,
                temp_path: None,
                weight: size,
            },
            size,
        )
    };
    Ok(OpenedConcatMember {
        member,
        size,
        remote_hosts: Vec::new(),
    })
}

/// sftp:// URI 원격 파일을 이어 보기 멤버로 연다.
/// open_remote_internal과 같은 규칙으로 열되 탭으로 등록하지 않고
/// 에이전트 세션은 붙이지 않는다 (멤버 인덱싱은 항상 로컬 코어가 한다).
/// 실패하면 SftpPool 참조를 되돌려 연결 누수를 막는다.
fn open_concat_sftp(state: &AppState, path: &str) -> Result<OpenedConcatMember, String> {
    let uri = RemoteUri::parse(path).ok_or_else(|| {
        format!("잘못된 원격 경로입니다: '{path}' (sftp://호스트/경로 형식이어야 합니다)")
    })?;
    match open_concat_sftp_inner(state, path, &uri) {
        Ok(mut opened) => {
            opened.remote_hosts.push(uri.host.clone());
            Ok(opened)
        }
        Err(e) => {
            state.remote_pool.release(&uri.host);
            Err(e)
        }
    }
}

/// sftp 멤버 열기 본체. 실패 시 Err를 반환하며 pool.release는 호출 측이 담당한다.
fn open_concat_sftp_inner(
    state: &AppState,
    path: &str,
    uri: &RemoteUri,
) -> Result<OpenedConcatMember, String> {
    let reader = state
        .remote_pool
        .open_file(uri)
        .map_err(|e| format!("원격 파일을 열 수 없습니다 ('{path}'): {e}"))?;
    // size는 원격의 압축 크기(gz면 압축 바이트 수)를 표시한다
    let size = reader
        .stat_len()
        .map_err(|e| format!("원격 파일 크기를 확인할 수 없습니다 ('{path}'): {e}"))?;
    let member = member_from_reader(reader, size, path)?;
    Ok(OpenedConcatMember {
        member,
        size,
        remote_hosts: Vec::new(),
    })
}

/// s3:// URI 객체를 이어 보기 멤버로 연다.
/// open_s3_internal과 같은 인증 규칙을 쓰되 탭으로 등록하지 않는다.
/// close 시 별도 해제가 필요 없다 — S3Pool의 클라이언트는 캐시에서 재사용된다.
fn open_concat_s3(state: &AppState, path: &str) -> Result<OpenedConcatMember, String> {
    let uri = S3Uri::parse(path).ok_or_else(|| {
        format!("잘못된 S3 경로입니다: '{path}' (s3://버킷/키 형식이어야 합니다)")
    })?;
    let auth = match &uri.conn {
        Some(id) => {
            let (creds, _name) = crate::s3_connections::resolve_for_open(state, id)?;
            S3Auth::Static(creds)
        }
        None => S3Auth::Profile(state.s3_profile()),
    };
    let reader = state
        .s3_pool
        .open_object(&auth, &uri)
        .map_err(|e| format!("S3 객체를 열 수 없습니다 ('{path}'): {e}"))?;
    if let Some(id) = &uri.conn {
        crate::s3_connections::touch_last_used(state, id);
    }
    let size = reader
        .stat_len()
        .map_err(|e| format!("S3 객체 크기를 확인할 수 없습니다 ('{path}'): {e}"))?;
    let member = member_from_reader(reader, size, path)?;
    Ok(OpenedConcatMember {
        member,
        size,
        remote_hosts: Vec::new(),
    })
}

/// 경로 한 개를 open_file_internal과 같은 규칙(로컬, .gz, sftp://, s3://)으로
/// 이어 보기 멤버로 연다.
fn open_concat_member(state: &AppState, path: &str) -> Result<OpenedConcatMember, String> {
    if path.starts_with("sftp://") {
        open_concat_sftp(state, path)
    } else if path.starts_with("s3://") {
        open_concat_s3(state, path)
    } else {
        open_concat_local(path)
    }
}

/// 경로 목록을 순서대로 이어 붙인 가상 문서를 연다.
/// 이름순 정렬 등 멤버 순서는 호출자가 정해 넘긴다.
/// 하나라도 못 열면 어떤 파일이 왜 실패했는지 포함한 에러로 전체가 실패한다
/// (빈 파일은 허용). 멤버 수 상한은 MAX_CONCAT_MEMBERS다.
#[tauri::command]
pub async fn open_concat(
    app: tauri::AppHandle,
    paths: Vec<String>,
    on_progress: Channel<ConcatProgressDto>,
) -> Result<ConcatInfo, String> {
    // 멤버 열기(파일 IO, 원격 풀의 block_on)는 비동기 런타임 안에서 하면 안 되므로
    // 블로킹 스레드에서 수행하고 AppState는 AppHandle로 다시 얻는다
    tauri::async_runtime::spawn_blocking(move || {
        let st = app.state::<AppState>();
        open_concat_blocking(st.inner(), paths, on_progress)
    })
    .await
    .map_err(|e| format!("이어 보기 열기 비동기 태스크 실패: {e}"))?
}

/// open_concat 본체 (블로킹).
fn open_concat_blocking(
    state: &AppState,
    paths: Vec<String>,
    on_progress: Channel<ConcatProgressDto>,
) -> Result<ConcatInfo, String> {
    if paths.is_empty() {
        return Err("이어 볼 파일을 하나 이상 선택해야 합니다.".to_string());
    }
    if paths.len() > MAX_CONCAT_MEMBERS {
        return Err(format!(
            "이어 볼 파일은 최대 {MAX_CONCAT_MEMBERS}개입니다 ({}개).",
            paths.len()
        ));
    }

    // 멤버를 순서대로 연다. 중간에 실패하면 이미 연 멤버의 임시 파일과
    // 원격 호스트 참조를 정리하고 어떤 파일이 왜 실패했는지를 보고한다.
    let mut members = Vec::with_capacity(paths.len());
    let mut remote_hosts = Vec::new();
    for path in &paths {
        match open_concat_member(state, path) {
            Ok(opened) => {
                remote_hosts.extend(opened.remote_hosts.iter().cloned());
                members.push(opened);
            }
            Err(e) => {
                for opened in &members {
                    if let Some(tp) = &opened.member.temp_path {
                        let _ = std::fs::remove_file(tp);
                    }
                }
                for host in &remote_hosts {
                    state.remote_pool.release(host);
                }
                return Err(e);
            }
        }
    }

    let member_infos: Vec<ConcatMemberInfo> = paths
        .iter()
        .zip(members.iter())
        .map(|(path, opened)| ConcatMemberInfo {
            path: path.clone(),
            display_name: display_name_of(path),
            size: opened.size,
            line_count: 0,
            start_line: None,
        })
        .collect();
    let total_size: u64 = members.iter().map(|m| m.size).sum();
    let member_paths: Vec<String> = paths.clone();
    let member_display_names: Vec<String> = paths.iter().map(|p| display_name_of(p)).collect();
    let member_sizes: Vec<u64> = members.iter().map(|m| m.size).collect();
    let core_members: Vec<ConcatMember> = members.into_iter().map(|m| m.member).collect();

    let cancel = Arc::new(AtomicBool::new(false));
    let concat = ConcatDoc {
        doc: riffle_core::ConcatDoc::new(core_members),
        member_paths,
        member_display_names,
        member_sizes,
        remote_hosts,
    };
    let id = state.insert_concat(concat, cancel.clone());
    let concat = state.get_concat(id)?;

    std::thread::spawn(move || {
        run_concat_build(concat, cancel, on_progress);
    });

    Ok(ConcatInfo {
        id,
        kind: "concat".to_string(),
        path: format!("concat://{id}"),
        total_size,
        members: member_infos,
    })
}

/// 이어 보기 멤버의 표시 경로 목록을 반환한다 (세션 복원·병합 전환용).
#[tauri::command]
pub async fn concat_member_paths(
    state: tauri::State<'_, AppState>,
    id: u32,
) -> Result<Vec<String>, String> {
    Ok(state.get_concat(id)?.member_paths.clone())
}

/// 이어 보기 멤버 정보(경로, 표시 이름, 크기, 확정 줄 수)를 반환한다.
#[tauri::command]
pub async fn concat_members(
    state: tauri::State<'_, AppState>,
    id: u32,
) -> Result<Vec<ConcatMemberInfo>, String> {
    let concat = state.get_concat(id)?;
    Ok((0..concat.member_paths.len())
        .map(|m| ConcatMemberInfo {
            path: concat.member_paths[m].clone(),
            display_name: concat.member_display_names[m].clone(),
            size: concat.member_sizes[m],
            line_count: concat.doc.member_line_count(m),
            start_line: concat.doc.member_start(m),
        })
        .collect())
}

/// 셸 스타일 패턴을 펼쳐 일치하는 로컬 파일 목록을 이름순으로 반환한다.
/// 디렉터리 부분의 와일드카드 등 잘못된 패턴은 에러다.
#[tauri::command]
pub async fn expand_glob_paths(pattern: String) -> Result<Vec<GlobPathDto>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let paths = riffle_core::expand_glob(&pattern).map_err(|e| e.to_string())?;
        Ok(paths
            .into_iter()
            .map(|p| GlobPathDto {
                size: std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0),
                path: p.to_string_lossy().into_owned(),
            })
            .collect::<Vec<_>>())
    })
    .await
    .map_err(|e| format!("경로 펼치기 비동기 태스크 실패: {e}"))?
}

/// 이어 보기 인덱싱 백그라운드 스레드 본체.
/// 코어 ConcatDoc::build가 멤버를 내부 작업자 풀로 병렬 인덱싱한다.
/// 진행률은 50ms 스로틀, 첫/마지막은 항상 전송한다.
fn run_concat_build(
    concat: Arc<ConcatDoc>,
    cancel: Arc<AtomicBool>,
    on_progress: Channel<ConcatProgressDto>,
) {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut is_first = true;
        let mut last_send = Instant::now();
        concat.doc.build(&cancel, &mut |p| {
            let now = Instant::now();
            let should_send =
                is_first || p.done || now.duration_since(last_send) >= Duration::from_millis(50);
            if !should_send {
                return;
            }
            is_first = false;
            last_send = now;
            // 완료 이벤트에는 멤버별 확정 줄 수를 실어 멤버 lineCount를 갱신한다
            let member_line_counts = p.done.then(|| {
                (0..concat.doc.member_count())
                    .map(|m| concat.doc.member_line_count(m))
                    .collect::<Vec<u64>>()
            });
            let dto = ConcatProgressDto {
                processed_bytes: p.processed_bytes,
                total_bytes: p.total_bytes,
                line_count: p.line_count,
                done_members: p.done_members as u64,
                total_members: p.total_members as u64,
                done: p.done,
                error: None,
                member_line_counts,
            };
            if let Err(e) = on_progress.send(dto) {
                eprintln!("이어 보기 진행률 채널 전송 오류: {e}");
            }
        })
    }));

    // 오류가 있으면 error 필드로 알리는 최종 이벤트를 보낸다.
    let error = match &result {
        Ok(Ok(())) => None,
        Ok(Err(e)) => Some(e.to_string()),
        Err(payload) => {
            let msg = if let Some(s) = payload.downcast_ref::<&str>() {
                (*s).to_string()
            } else if let Some(s) = payload.downcast_ref::<String>() {
                s.clone()
            } else {
                "이어 보기 스레드 실행 중 알 수 없는 패닉이 발생했습니다.".to_string()
            };
            Some(msg)
        }
    };
    if let Some(msg) = error {
        let p = concat.doc.progress();
        let _ = on_progress.send(ConcatProgressDto {
            processed_bytes: p.processed_bytes,
            total_bytes: p.total_bytes,
            line_count: p.line_count,
            done_members: p.done_members as u64,
            total_members: p.total_members as u64,
            done: false,
            error: Some(msg),
            member_line_counts: None,
        });
    }
}

/// 이어 보기 문서에 대한 백그라운드 검색 스레드 본체.
/// 각 멤버에 기존 search_filtered를 실행하고 결과 (멤버, 줄)을
/// map_positions로 전체 줄 번호로 변환해 정렬된 results에 채운다.
/// 멤버 순서가 전체 순서이므로 결과도 오름차순이다.
pub fn run_concat_search(
    concat: Arc<ConcatDoc>,
    matcher: Matcher,
    filter_set: Option<Arc<FilterSet>>,
    search_state: Arc<SearchState>,
    on_event: Channel<SearchEvent>,
) {
    let cancel = search_state.cancel.clone();
    let results = search_state.results.clone();
    let done = search_state.done.clone();
    let capped = search_state.capped.clone();
    let panic_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let doc = &concat.doc;
        let nmem = doc.member_count();
        let total_bytes: u64 = doc.members().iter().map(|f| f.source().len()).sum();
        let mut per_member: Vec<Vec<u64>> = vec![Vec::new(); nmem];

        let mut last_progress_send = Instant::now();
        let mut sent_first_match = false;
        let mut scanned_base = 0u64;
        let mut match_base = 0u64;
        let mut cancelled = false;
        let mut hit_cap = false;

        for (m, file) in doc.members().iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                cancelled = true;
                break;
            }
            let outcome = riffle_core::search_filtered(
                file,
                &matcher,
                filter_set.as_deref(),
                &cancel,
                &mut |batch| {
                    per_member[m].extend_from_slice(batch);
                },
                &mut |p| {
                    let now = Instant::now();
                    let total_match = match_base + p.match_count;
                    let is_first_match = !sent_first_match && total_match > 0;
                    let should_send = is_first_match
                        || now.duration_since(last_progress_send) >= Duration::from_millis(50);
                    if should_send {
                        if is_first_match {
                            sent_first_match = true;
                        }
                        last_progress_send = now;
                        let _ = on_event.send(SearchEvent::Progress {
                            scanned_bytes: scanned_base + p.scanned_bytes,
                            total_bytes,
                            match_count: total_match,
                        });
                    }
                },
            );
            match outcome {
                Ok(riffle_core::SearchOutcome::Completed { .. }) => {}
                Ok(riffle_core::SearchOutcome::Capped { .. }) => {
                    hit_cap = true;
                    break;
                }
                Ok(riffle_core::SearchOutcome::Cancelled) => {
                    cancelled = true;
                    break;
                }
                Err(err) => {
                    let _ = on_event.send(SearchEvent::Error {
                        message: err.to_string(),
                    });
                    return;
                }
            }
            scanned_base += file.source().len();
            match_base += per_member[m].len() as u64;
        }

        if cancelled && !hit_cap {
            let _ = on_event.send(SearchEvent::Cancelled);
            return;
        }

        // 멤버별 결과는 오름차순 — 오프셋을 더해 전체 줄 번호로 옮긴다
        let mapped = doc.map_positions(&per_member);
        let total = mapped.len() as u64;
        if let Ok(mut lock) = results.write() {
            *lock = mapped;
        }
        done.store(true, Ordering::Relaxed);
        capped.store(hit_cap, Ordering::Relaxed);
        let _ = on_event.send(SearchEvent::Done {
            total,
            capped: hit_cap,
        });
    }));

    if let Err(panic_payload) = panic_result {
        let msg = if let Some(s) = panic_payload.downcast_ref::<&str>() {
            s.to_string()
        } else if let Some(s) = panic_payload.downcast_ref::<String>() {
            s.clone()
        } else {
            "검색 스레드 실행 중 알 수 없는 패닉이 발생했습니다.".to_string()
        };
        let _ = on_event.send(SearchEvent::Error { message: msg });
    }
}

/// 이어 보기 문서에 대한 백그라운드 필터 스캔 스레드 본체.
/// 각 멤버에 filter_scan을 실행하고 결과를 map_positions로 전체 줄 번호
/// LineSet에 채운다.
pub fn run_concat_filter_scan(
    concat: Arc<ConcatDoc>,
    filter_state: Arc<crate::state::FilterState>,
    on_event: Channel<SearchEvent>,
) {
    let panic_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let doc = &concat.doc;
        let nmem = doc.member_count();
        let total_bytes: u64 = doc.members().iter().map(|f| f.source().len()).sum();
        let mut per_member: Vec<Vec<u64>> = vec![Vec::new(); nmem];

        let mut last_progress_send = Instant::now();
        let mut sent_first_match = false;
        let mut scanned_base = 0u64;
        let mut match_base = 0u64;
        let mut cancelled = false;

        for (m, file) in doc.members().iter().enumerate() {
            if filter_state.cancel.load(Ordering::Relaxed) {
                cancelled = true;
                break;
            }
            let outcome = riffle_core::filter_scan(
                file,
                filter_state.set.as_ref(),
                &filter_state.cancel,
                &mut |batch| {
                    per_member[m].extend_from_slice(batch);
                },
                &mut |p| {
                    let now = Instant::now();
                    let total_match = match_base + p.match_count;
                    let is_first_match = !sent_first_match && total_match > 0;
                    let should_send = is_first_match
                        || now.duration_since(last_progress_send) >= Duration::from_millis(50);
                    if should_send {
                        if is_first_match {
                            sent_first_match = true;
                        }
                        last_progress_send = now;
                        let _ = on_event.send(SearchEvent::Progress {
                            scanned_bytes: scanned_base + p.scanned_bytes,
                            total_bytes,
                            match_count: total_match,
                        });
                    }
                },
            );
            match outcome {
                Ok(riffle_core::SearchOutcome::Completed { .. })
                | Ok(riffle_core::SearchOutcome::Capped { .. }) => {}
                Ok(riffle_core::SearchOutcome::Cancelled) => {
                    cancelled = true;
                    break;
                }
                Err(err) => {
                    let _ = on_event.send(SearchEvent::Error {
                        message: err.to_string(),
                    });
                    return;
                }
            }
            scanned_base += file.source().len();
            match_base += per_member[m].len() as u64;
        }

        // 취소됐어도 이미 모은 결과는 유지한다 (기존 필터 스캔과 같은 규칙)
        let mapped = doc.map_positions(&per_member);
        let capped = {
            let mut lines = filter_state
                .lines
                .write()
                .unwrap_or_else(|p| p.into_inner());
            for pos in mapped {
                lines.push_line(pos);
            }
            lines.range_count() > riffle_core::MAX_FILTER_RANGES
        };
        if capped {
            filter_state.capped.store(true, Ordering::Relaxed);
        }
        let total = {
            let lines = filter_state.lines.read().unwrap_or_else(|p| p.into_inner());
            lines.len()
        };
        if cancelled && !capped {
            let _ = on_event.send(SearchEvent::Cancelled);
        } else {
            filter_state.done.store(true, Ordering::Relaxed);
            let _ = on_event.send(SearchEvent::Done { total, capped });
        }
    }));

    if let Err(panic_payload) = panic_result {
        let msg = if let Some(s) = panic_payload.downcast_ref::<&str>() {
            s.to_string()
        } else if let Some(s) = panic_payload.downcast_ref::<String>() {
            s.clone()
        } else {
            "필터 스캔 스레드 실행 중 알 수 없는 패닉이 발생했습니다.".to_string()
        };
        let _ = on_event.send(SearchEvent::Error { message: msg });
    }
}

/// 이어 보기 문서에 대한 백그라운드 개요 스캔 스레드 본체 (overview.rs에서 호출).
/// 인덱싱이 끝난 멤버에 대해 compute_overview를 실행하고 combine_overviews로
/// 합친다. 진행 중인 멤버는 그 시점까지 확인된 부분만 개요에 반영된다.
pub fn run_concat_overview(
    concat: Arc<ConcatDoc>,
    local_offset_minutes: i32,
    job: Arc<OverviewJob>,
    on_event: Channel<OverviewEvent>,
) {
    let panic_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // 진행률 이벤트는 100ms 이상 간격으로만 보낸다 (마지막 1.0은 항상 보냄)
        let mut last_send = Instant::now()
            .checked_sub(Duration::from_millis(100))
            .unwrap_or_else(Instant::now);
        let mut send_progress = |fraction: f64| {
            let now = Instant::now();
            if fraction >= 1.0 || now.duration_since(last_send) >= Duration::from_millis(100) {
                last_send = now;
                let _ = on_event.send(OverviewEvent::Progress { fraction });
            }
        };

        let doc = &concat.doc;
        let ctx = TsContext {
            local_offset_minutes,
            default_year: year_of_unix_secs(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0),
            ),
        };
        let total_bytes: u64 = doc.members().iter().map(|f| f.source().len()).sum();

        let mut items: Vec<(u64, riffle_core::Overview)> = Vec::new();
        let mut byte_base = 0u64;
        let mut cancelled = false;
        for (m, file) in doc.members().iter().enumerate() {
            if job.cancel.load(Ordering::Relaxed) {
                cancelled = true;
                break;
            }
            let member_bytes = file.source().len().max(1);
            let mut member_progress = |frac: f64| {
                send_progress(
                    (byte_base as f64 + member_bytes as f64 * frac) / (total_bytes.max(1) as f64),
                );
            };
            match riffle_core::compute_overview(file, &ctx, &job.cancel, &mut member_progress) {
                Ok(Some(ov)) => {
                    // 멤버 시작 전체 줄 번호를 알 수 없는(누적 합 미확정) 멤버는 건너뛴다
                    if let Some(start) = doc.member_start(m) {
                        items.push((start, ov));
                    }
                }
                Ok(None) => {
                    cancelled = true;
                    break;
                }
                Err(e) => {
                    let _ = on_event.send(OverviewEvent::Error {
                        message: e.to_string(),
                    });
                    return;
                }
            }
            byte_base += member_bytes;
        }

        if cancelled {
            let _ = on_event.send(OverviewEvent::Cancelled);
            return;
        }

        let items_ref: Vec<(u64, &riffle_core::Overview)> =
            items.iter().map(|(s, o)| (*s, o)).collect();
        let ov = riffle_core::combine_overviews(&items_ref);
        let done = OverviewEvent::Done {
            line_count: ov.line_count,
            pos_error: ov.pos_error.clone(),
            pos_warn: ov.pos_warn.clone(),
            has_time: !ov.seconds.is_empty(),
            error_total: ov.pos_error.iter().map(|&v| v as u64).sum(),
            warn_total: ov.pos_warn.iter().map(|&v| v as u64).sum(),
        };
        *job.result.lock().unwrap_or_else(|p| p.into_inner()) = Some(Arc::new(ov));
        let _ = on_event.send(done);
    }));

    if let Err(panic_payload) = panic_result {
        let msg = if let Some(s) = panic_payload.downcast_ref::<&str>() {
            s.to_string()
        } else if let Some(s) = panic_payload.downcast_ref::<String>() {
            s.clone()
        } else {
            "개요 스캔 스레드 실행 중 알 수 없는 패닉이 발생했습니다.".to_string()
        };
        let _ = on_event.send(OverviewEvent::Error { message: msg });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicU64 as StdAtomicU64;

    /// 내용으로 임시 파일을 만들고 이어 보기 멤버로 열어 AppState 없이
    /// ConcatDoc을 구성해 인덱싱한다. 반환된 경로는 테스트 끝에서 삭제한다.
    fn make_temp(prefix: &str, content: &[u8]) -> PathBuf {
        static COUNTER: StdAtomicU64 = StdAtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "riffle_tauri_concat_{}_{}_{}.log",
            prefix,
            std::process::id(),
            id
        ));
        std::fs::write(&path, content).expect("임시 파일 쓰기 실패");
        path
    }

    /// 로컬·gz 경로 목록으로 이어 보기 문서를 만들고 인덱싱해 상태에 등록한다.
    fn open_concat_doc(state: &AppState, paths: &[&str]) -> (Arc<ConcatDoc>, u32) {
        let mut members = Vec::new();
        for path in paths {
            members.push(open_concat_local(path).expect("멤버 열기 실패").member);
        }
        let concat = ConcatDoc {
            doc: riffle_core::ConcatDoc::new(members),
            member_paths: paths.iter().map(|p| p.to_string()).collect(),
            member_display_names: paths.iter().map(|p| display_name_of(p)).collect(),
            member_sizes: vec![0; paths.len()],
            remote_hosts: Vec::new(),
        };
        concat
            .doc
            .build(&AtomicBool::new(false), &mut |_| {})
            .expect("인덱싱 실패");
        let id = state.insert_concat(concat, Arc::new(AtomicBool::new(false)));
        (state.get_concat(id).unwrap(), id)
    }

    #[test]
    fn concat_open_and_read_local_and_gz() {
        let state = AppState::default();
        // 로컬 3파일 + gz 1개
        let p1 = make_temp("cl_a", b"a1\na2\n");
        let p2 = make_temp("cl_b", b"b1\n");
        let p3 = make_temp("cl_c", b"");

        // "g1\ng2\ng3\n"을 gzip -n으로 미리 압축해 둔 바이트
        // (src-tauri는 압축기 의존성이 없으므로 상수로 둔다)
        let gz_bytes: &[u8] = &[
            0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03, 0x4b, 0x37, 0xe4, 0x4a,
            0x37, 0xe2, 0x4a, 0x37, 0xe6, 0x02, 0x00, 0x85, 0x91, 0x97, 0xcb, 0x09, 0x00, 0x00,
            0x00,
        ];
        let pgz = make_temp("cl_gz", gz_bytes);

        let paths = [
            p1.to_string_lossy().into_owned(),
            p2.to_string_lossy().into_owned(),
            p3.to_string_lossy().into_owned(),
            pgz.to_string_lossy().into_owned(),
        ];
        let paths_ref: Vec<&str> = paths.iter().map(|s| s.as_str()).collect();
        let (concat, id) = open_concat_doc(&state, &paths_ref);

        assert_eq!(concat.doc.member_count(), 4);
        // 줄 수 합 = 2 + 1 + 0 + 3 = 6
        assert_eq!(concat.doc.line_count(), 6);
        assert_eq!(concat.doc.locate(4), Some((3, 1)));

        // 줄 읽기: 멤버 경계를 넘는 범위
        let dtos = read_concat_positions(&concat.doc, &[1, 2, 3, 4], None, None).unwrap();
        assert_eq!(dtos.len(), 4);
        assert_eq!(dtos[0].no, 1);
        assert_eq!(dtos[0].source, Some(0));
        assert_eq!(dtos[0].source_line, Some(1));
        assert_eq!(dtos[1].text, "b1");
        assert_eq!(dtos[1].source, Some(1));
        assert_eq!(dtos[2].text, "g1");
        assert_eq!(dtos[2].source, Some(3));
        assert_eq!(dtos[2].source_line, Some(0));

        // 멤버 경로 복원용 목록
        assert_eq!(concat.member_paths, paths);

        // 검색: 멤버별 매치가 전체 줄 번호로 옮겨진다
        let matcher = Matcher::new(
            "2",
            riffle_core::SearchOptions {
                regex: false,
                case_sensitive: true,
            },
        )
        .unwrap();
        let cancel = AtomicBool::new(false);
        let mut per_member: Vec<Vec<u64>> = vec![Vec::new(); concat.doc.member_count()];
        for (m, f) in concat.doc.members().iter().enumerate() {
            riffle_core::search_filtered(
                f,
                &matcher,
                None,
                &cancel,
                &mut |b| per_member[m].extend_from_slice(b),
                &mut |_| {},
            )
            .expect("검색 실패");
        }
        // a2(전체 1: 멤버0 줄1) + g2(전체 4: 멤버3 줄1)
        assert_eq!(concat.doc.map_positions(&per_member), vec![1, 4]);

        for p in [&p1, &p2, &p3, &pgz] {
            let _ = std::fs::remove_file(p);
        }
        let _ = id;
    }

    #[test]
    fn concat_close_releases_member() {
        let state = AppState::default();
        let p1 = make_temp("cl_d", b"x\n");
        let (concat, id) = open_concat_doc(&state, &[p1.to_string_lossy().as_ref()]);
        assert_eq!(concat.doc.line_count(), 1);
        state.close_file(id);
        assert!(state.get_doc(id).is_err());
        let _ = std::fs::remove_file(&p1);
    }

    #[test]
    fn concat_sftp_member_opens() {
        // 기존 sftp 테스트와 같은 방식: 로컬 sftp-server를 Command transport로
        // 쓰는 풀을 만들어 sftp:// 로컬 파일을 멤버로 연다
        if !Path::new("/usr/libexec/sftp-server").exists() {
            return;
        }
        let state = AppState {
            remote_pool: riffle_remote::SftpPool::new(riffle_remote::Transport::Command(vec![
                "/usr/libexec/sftp-server".to_string(),
            ])),
            ..Default::default()
        };
        let p = make_temp("cl_sftp", b"r1\nr2\n");
        let uri = format!("sftp://testhost{}", p.to_string_lossy());
        let opened = open_concat_sftp(&state, &uri).expect("sftp 멤버 열기 실패");
        assert_eq!(opened.size, 6);
        assert_eq!(opened.remote_hosts, vec!["testhost".to_string()]);

        let concat = ConcatDoc {
            doc: riffle_core::ConcatDoc::new(vec![opened.member]),
            member_paths: vec![uri.clone()],
            member_display_names: vec![display_name_of(&uri)],
            member_sizes: vec![opened.size],
            remote_hosts: opened.remote_hosts,
        };
        concat
            .doc
            .build(&AtomicBool::new(false), &mut |_| {})
            .expect("sftp 멤버 인덱싱 실패");
        assert_eq!(concat.doc.line_count(), 2);
        let dtos = read_concat_positions(&concat.doc, &[0, 1], None, None).unwrap();
        assert_eq!(dtos[0].text, "r1");
        assert_eq!(dtos[1].text, "r2");
        let _ = std::fs::remove_file(&p);
    }
}
