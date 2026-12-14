use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::JoinHandle;

use riffle_core::{Columns, FilterSet, LineSet, LogFile, MergeIndex};
use riffle_remote::{AgentSession, S3Pool, S3StaticCreds, SftpPool, Transport};

use crate::commands::FilterSpecDto;
use crate::tail::TailLoopMsg;

/// tail 모드 감시 스레드 핸들
pub struct TailHandle {
    /// 감시 중지 플래그
    pub stop: Arc<AtomicBool>,
    /// 감시 루프 깨우기 채널 (Stop 전송 시 대기 없이 즉시 종료)
    pub wake: std::sync::mpsc::Sender<TailLoopMsg>,
    /// 감시 스레드
    pub thread: JoinHandle<()>,
}

/// 열려 있는 문서의 종류: 단일 로그 파일, 시간순 병합 뷰, 순서대로 이어 붙인 이어 보기 뷰
#[derive(Clone)]
pub enum Doc {
    /// 단일 로그 파일
    File(Arc<LogFile>),
    /// 병합 뷰. 희소 병합 인덱스가 원본 LogFile들을 Arc로 계속 보유하므로
    /// 원본 탭이 닫혀도 병합 탭은 동작한다.
    Merge(Arc<MergeDoc>),
    /// 이어 보기 뷰. 코어 ConcatDoc이 멤버 LogFile들을 Arc로 보유한다.
    Concat(Arc<ConcatDoc>),
}

impl Doc {
    /// 단일 파일 문서면 LogFile을 반환한다 (병합·이어 보기 문서면 None).
    pub fn as_file(&self) -> Option<&Arc<LogFile>> {
        match self {
            Doc::File(f) => Some(f),
            Doc::Merge(_) | Doc::Concat(_) => None,
        }
    }

    /// 오류 메시지용 문서 종류 이름을 반환한다.
    pub fn kind_name(&self) -> &'static str {
        match self {
            Doc::File(_) => "단일 파일",
            Doc::Merge(_) => "병합 파일",
            Doc::Concat(_) => "이어 보기 파일",
        }
    }
}

/// 병합 문서: 희소 병합 인덱스와 원본 표시 경로 스냅샷
pub struct MergeDoc {
    /// 희소 병합 인덱스 (원본 Arc<LogFile> 보유)
    pub index: MergeIndex,
    /// 원본별 표시 경로 (merge_sources 응답용, open_merge 시점 스냅샷)
    pub source_paths: Vec<String>,
}

/// 이어 보기 문서: 코어 ConcatDoc과 멤버 표시 정보 스냅샷
pub struct ConcatDoc {
    /// 이어 보기 가상 문서 (멤버 Arc<LogFile> 보유)
    pub doc: riffle_core::ConcatDoc,
    /// 멤버별 표시 경로 (concat_member_paths 응답용, open_concat 시점 스냅샷)
    pub member_paths: Vec<String>,
    /// 멤버별 표시 이름 (마지막 경로 세그먼트)
    pub member_display_names: Vec<String>,
    /// 멤버별 크기 스냅샷 (gz는 압축 크기)
    pub member_sizes: Vec<u64>,
    /// 닫을 때 remote_pool.release할 호스트 목록 (sftp 멤버마다 하나씩)
    pub remote_hosts: Vec<String>,
}

/// 열려 있는 단일 로그 파일의 상태 정보
pub struct OpenFile {
    /// 문서 핸들 (단일 파일 또는 병합 뷰)
    pub doc: Doc,
    /// 인덱싱/작업 취소 플래그
    pub cancel: Arc<AtomicBool>,
    /// 파일 경로 (tail 감시 대상 디렉터리 결정용)
    pub path: PathBuf,
    /// tail 모드 감시 핸들 (켜져 있을 때만 존재)
    pub tail: Option<TailHandle>,
    /// gzip 압축 파일 여부 (tail 모드 미지원 판정용)
    pub compressed: bool,
    /// 컬럼 뷰용 감지된 컬럼 정보 캐시 (첫 요청 시 감지해 파일 단위로 고정)
    pub columns: ColumnsCache,
    /// 원격 에이전트 세션 (에이전트가 켜진 sftp 파일만).
    /// 인덱싱·검색·필터 위임에 사용하며, 줄 읽기는 SFTP 경로를 그대로 쓴다.
    pub agent: Option<Arc<AgentSession>>,
}

/// OpenFile에 보관하는 컬럼 감지 캐시 타입
pub type ColumnsCache = Arc<Mutex<Option<Columns>>>;

/// 파일의 컬럼 정보를 반환한다. 캐시를 우선 확인하고 없으면 detect_columns으로
/// 감지해 캐시에 저장한다. 표본 읽기(최대 1MB)가 발생하므로 블로킹 가능한
/// 컨텍스트에서 호출한다.
pub fn detect_columns_cached(file: &LogFile, cache: &ColumnsCache) -> Result<Columns, String> {
    let mut cached = cache.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(cols) = cached.as_ref() {
        return Ok(cols.clone());
    }
    let cols = riffle_core::detect_columns(file).map_err(|e| e.to_string())?;
    *cached = Some(cols.clone());
    Ok(cols)
}

/// 단일 검색 세션의 상태 정보
pub struct SearchState {
    /// 검색 고유 ID
    pub id: u32,
    /// 대상 파일 ID
    pub file_id: u32,
    /// 검색 작업 취소 플래그
    pub cancel: Arc<AtomicBool>,
    /// 매치된 줄 번호 목록 (오름차순)
    pub results: Arc<RwLock<Vec<u64>>>,
    /// 검색 완료 여부 플래그
    pub done: Arc<AtomicBool>,
    /// 결과 상한(1,000만 건) 도달 여부 플래그
    pub capped: Arc<AtomicBool>,
}

/// 단일 다중 필터 세션의 상태 정보.
/// lines는 보이는 줄 번호의 압축 집합(LineSet)이며 스캔 스레드와
/// tail 갱신 스레드가 함께 쓴다 (내부 RwLock으로 직렬화).
pub struct FilterState {
    /// 필터 고유 ID
    pub id: u32,
    /// 대상 파일 ID
    pub file_id: u32,
    /// 프론트에서 받은 필터 조건 (프리셋 저장/조회용)
    pub spec: FilterSpecDto,
    /// 컴파일된 필터 판정기
    pub set: Arc<FilterSet>,
    /// 보이는 줄 번호 집합 (오름차순 압축 구간)
    pub lines: Arc<RwLock<LineSet>>,
    /// 스캔 완료 여부 플래그
    pub done: Arc<AtomicBool>,
    /// 구간 수 상한(MAX_FILTER_RANGES) 도달 여부 플래그
    pub capped: Arc<AtomicBool>,
    /// 필터 작업 취소 플래그
    pub cancel: Arc<AtomicBool>,
}

impl FilterState {
    /// tail 추가분 [old_line_count-1, new_line_count) 를 재판정해 lines에 반영한다.
    /// 이전 마지막 줄은 이어쓰여 내용이 바뀌었을 수 있으므로 먼저 제거한 뒤
    /// filter_lines_range로 다시 판정한다. capped 상태면 더 이상 반영하지 않는다.
    pub fn apply_appended(&self, file: &LogFile, old_line_count: u64, new_line_count: u64) {
        if self.capped.load(Ordering::Relaxed) {
            return;
        }
        let start = old_line_count.saturating_sub(1);
        {
            let mut lines = self.lines.write().unwrap_or_else(|p| p.into_inner());
            if old_line_count > 0 {
                lines.remove_line(start);
            }
        }
        let lines = Arc::clone(&self.lines);
        let capped = Arc::clone(&self.capped);
        let cancel = Arc::clone(&self.cancel);
        // I/O 오류는 tail 이벤트가 없으므로 무시한다 (다음 refresh가 재시도)
        let _ = riffle_core::filter_lines_range(
            file,
            self.set.as_ref(),
            start,
            new_line_count,
            &mut |batch| {
                let mut ls = lines.write().unwrap_or_else(|p| p.into_inner());
                for &n in batch {
                    ls.push_line(n);
                }
                if ls.range_count() > riffle_core::MAX_FILTER_RANGES {
                    capped.store(true, Ordering::Relaxed);
                    cancel.store(true, Ordering::Relaxed);
                }
            },
        );
    }
}

/// 활성 필터 상태 맵 (tail 스레드와 공유하므로 Arc)
pub type FilterMap = Arc<Mutex<HashMap<u32, Arc<FilterState>>>>;

/// 파일 하나의 개요 스캔 작업 상태 (파일당 최대 하나, 맵 키가 파일 ID).
/// 완료된 개요는 result 에 보관해 get_timeline 이 재사용한다.
pub struct OverviewJob {
    /// 대상 파일 ID
    pub file_id: u32,
    /// 스캔 취소 플래그
    pub cancel: Arc<AtomicBool>,
    /// 완료된 개요 결과 (진행 중/취소/실패면 None)
    pub result: Mutex<Option<Arc<riffle_core::Overview>>>,
}

/// 애플리케이션 전역 상태.
/// 열린 파일 목록과 파일 ID 발급 카운터, 검색 상태 목록을 관리한다.
pub struct AppState {
    /// ID별 열린 파일 맵
    pub files: Mutex<HashMap<u32, OpenFile>>,
    /// ID별 활성 검색 상태 맵
    pub searches: Mutex<HashMap<u32, Arc<SearchState>>>,
    /// ID별 활성 필터 상태 맵 (tail 스레드와 공유)
    pub filters: FilterMap,
    /// 파일 ID별 개요 스캔 작업 맵 (파일당 최대 하나)
    pub overviews: Mutex<HashMap<u32, Arc<OverviewJob>>>,
    /// ID별 진행 중인 원격 목록 스트리밍의 취소 플래그 맵.
    /// 작업이 끝나면 스레드가 스스로 항목을 제거한다.
    pub listings: Mutex<HashMap<u32, Arc<AtomicBool>>>,
    /// 다음에 발급할 목록 스트리밍 작업 ID
    pub next_listing_id: AtomicU32,
    /// 다음에 발급할 파일 ID
    pub next_id: AtomicU32,
    /// 다음에 발급할 검색 ID
    pub next_search_id: AtomicU32,
    /// 다음에 발급할 필터 ID
    pub next_filter_id: AtomicU32,
    /// 최근 파일 목록 (최근 순, 네이티브 메뉴 표시용)
    pub recent_files: Mutex<Vec<String>>,
    /// Finder 파일 연결로 열린 경로 목록 (콜드 스타트 시 프론트 리스너 등록 전 도착분)
    pub pending_open: Mutex<Vec<String>>,
    /// 터미널 riffle 명령의 .riffle-list 목록 파일에서 파싱한 열기 요청
    /// (콜드 스타트 시 프론트 리스너 등록 전 도착분)
    pub pending_requests: Mutex<Vec<crate::cli::OpenRequestDto>>,
    /// 프론트가 take_pending_open을 호출했는지 여부 (호출 = 프론트 준비 완료)
    pub front_ready: AtomicBool,
    /// 원격(SFTP) 연결 풀. 앱 전역으로 하나만 두고 호스트별 참조 카운트로 관리한다.
    /// 테스트에서는 Transport::Command로 교체할 수 있다.
    pub remote_pool: SftpPool,
    /// S3 객체 읽기 풀. 앱 전역으로 하나만 두고 (프로필, 리전)별 클라이언트를 캐시한다.
    /// 테스트에서는 S3Pool::with_endpoint로 가짜 서버를 지정할 수 있다.
    pub s3_pool: S3Pool,
    /// 마지막으로 선택한 AWS 프로필 (None이면 기본 자격 증명 체인).
    /// set_s3_profile이 settings.json 저장과 함께 갱신한다.
    pub s3_profile: Mutex<Option<String>>,
    /// 에이전트(서버 측 인덱싱·검색·필터)를 사용할 원격 호스트 목록.
    /// set_agent_enabled가 settings.json 저장과 함께 갱신한다.
    pub agent_hosts: Mutex<Vec<String>>,
    /// 로컬 에이전트 바이너리 디렉터리 (리소스 agents/).
    /// setup에서 설정하며, RIFFLE_AGENT_DIR 환경 변수가 이 경로보다 우선한다.
    pub agent_dir: Mutex<Option<PathBuf>>,
    /// s3-connections.json 파일 경로 (setup에서 1회 설정).
    /// 단위 테스트처럼 미설정이면 저장 연결 기능은 "연결 없음"으로 동작한다.
    pub s3_connections_path: Mutex<Option<PathBuf>>,
    /// S3 연결 id → Static 자격 증명 캐시.
    /// 파일 열기·탐색마다 키체인을 읽지 않기 위한 캐시이며,
    /// 연결 저장/삭제 시 해당 id가 무효화된다.
    pub s3_creds: Mutex<HashMap<String, S3StaticCreds>>,
}

impl Default for AppState {
    fn default() -> Self {
        Self {
            files: Mutex::new(HashMap::new()),
            searches: Mutex::new(HashMap::new()),
            filters: FilterMap::default(),
            overviews: Mutex::new(HashMap::new()),
            listings: Mutex::new(HashMap::new()),
            next_listing_id: AtomicU32::new(1),
            next_id: AtomicU32::new(1),
            next_search_id: AtomicU32::new(1),
            next_filter_id: AtomicU32::new(1),
            recent_files: Mutex::new(Vec::new()),
            pending_open: Mutex::new(Vec::new()),
            pending_requests: Mutex::new(Vec::new()),
            front_ready: AtomicBool::new(false),
            remote_pool: SftpPool::new(Transport::Ssh),
            s3_pool: S3Pool::new(),
            s3_profile: Mutex::new(None),
            agent_hosts: Mutex::new(Vec::new()),
            agent_dir: Mutex::new(None),
            s3_connections_path: Mutex::new(None),
            s3_creds: Mutex::new(HashMap::new()),
        }
    }
}

impl AppState {
    /// 새 열린 파일을 상태에 등록하고 고유 ID를 반환한다.
    pub fn insert_file(
        &self,
        file: Arc<LogFile>,
        cancel: Arc<AtomicBool>,
        path: PathBuf,
        compressed: bool,
    ) -> u32 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut files = self.files.lock().unwrap_or_else(|p| p.into_inner());
        files.insert(
            id,
            OpenFile {
                doc: Doc::File(file),
                cancel,
                path,
                tail: None,
                compressed,
                columns: Arc::new(Mutex::new(None)),
                agent: None,
            },
        );
        id
    }

    /// 새 병합 문서를 상태에 등록하고 고유 ID를 반환한다.
    /// 병합 인덱스가 원본 LogFile을 Arc로 보유하므로 원본 탭이 닫혀도 유지된다.
    pub fn insert_merge(&self, merge: MergeDoc, cancel: Arc<AtomicBool>) -> u32 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut files = self.files.lock().unwrap_or_else(|p| p.into_inner());
        files.insert(
            id,
            OpenFile {
                doc: Doc::Merge(Arc::new(merge)),
                cancel,
                path: PathBuf::from(format!("merge://{id}")),
                tail: None,
                compressed: false,
                columns: Arc::new(Mutex::new(None)),
                agent: None,
            },
        );
        id
    }

    /// 새 이어 보기 문서를 상태에 등록하고 고유 ID를 반환한다.
    /// 코어 ConcatDoc이 멤버 LogFile을 Arc로 보유하므로 원본 파일이
    /// 이동·삭제돼도 열려 있는 동안은 읽을 수 있다.
    pub fn insert_concat(&self, concat: ConcatDoc, cancel: Arc<AtomicBool>) -> u32 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut files = self.files.lock().unwrap_or_else(|p| p.into_inner());
        files.insert(
            id,
            OpenFile {
                doc: Doc::Concat(Arc::new(concat)),
                cancel,
                path: PathBuf::from(format!("concat://{id}")),
                tail: None,
                compressed: false,
                columns: Arc::new(Mutex::new(None)),
                agent: None,
            },
        );
        id
    }

    /// ID에 해당하는 문서 핸들을 조회한다 (단일 파일과 병합 뷰 모두).
    pub fn get_doc(&self, id: u32) -> Result<Doc, String> {
        let files = self.files.lock().unwrap_or_else(|p| p.into_inner());
        files
            .get(&id)
            .map(|f| f.doc.clone())
            .ok_or_else(|| format!("ID {}에 해당하는 열린 파일을 찾을 수 없습니다.", id))
    }

    /// ID에 해당하는 병합 문서를 조회한다. 없거나 병합 문서가 아니면 Err.
    pub fn get_merge(&self, id: u32) -> Result<Arc<MergeDoc>, String> {
        match self.get_doc(id)? {
            Doc::Merge(m) => Ok(m),
            other => Err(format!(
                "ID {id}는 병합 파일이 아닙니다 ({}).",
                other.kind_name()
            )),
        }
    }

    /// ID에 해당하는 이어 보기 문서를 조회한다. 없거나 이어 보기 문서가 아니면 Err.
    pub fn get_concat(&self, id: u32) -> Result<Arc<ConcatDoc>, String> {
        match self.get_doc(id)? {
            Doc::Concat(c) => Ok(c),
            other => Err(format!(
                "ID {id}는 이어 보기 파일이 아닙니다 ({}).",
                other.kind_name()
            )),
        }
    }

    /// ID에 해당하는 파일 핸들을 조회한다. 병합·이어 보기 문서에는 단일 파일
    /// 전용 동작(tail, 북마크 등)을 적용할 수 없으므로 Err를 반환한다.
    pub fn get_file(&self, id: u32) -> Result<Arc<LogFile>, String> {
        match self.get_doc(id)? {
            Doc::File(f) => Ok(f),
            other => Err(format!(
                "ID {id}는 {}라 이 동작을 지원하지 않습니다.",
                other.kind_name()
            )),
        }
    }

    /// ID에 해당하는 파일 핸들과 식별 경로를 함께 조회한다.
    /// 식별 경로는 열 때 기록된 문자열 그대로다
    /// (로컬은 canonical 경로, 원격은 sftp://·s3:// URI).
    /// 북마크처럼 파일을 경로/URI로 식별하는 기능에 사용한다.
    pub fn get_file_with_path(&self, id: u32) -> Result<(Arc<LogFile>, String), String> {
        let files = self.files.lock().unwrap_or_else(|p| p.into_inner());
        let open_file = files
            .get(&id)
            .ok_or_else(|| format!("ID {}에 해당하는 열린 파일을 찾을 수 없습니다.", id))?;
        match open_file.doc.as_file() {
            Some(f) => Ok((f.clone(), open_file.path.to_string_lossy().into_owned())),
            None => Err(format!(
                "ID {id}는 {}라 이 동작을 지원하지 않습니다.",
                open_file.doc.kind_name()
            )),
        }
    }

    /// ID에 해당하는 파일 핸들과 컬럼 캐시를 함께 반환한다.
    /// spawn_blocking 안에서 detect_columns_cached로 감지할 때 사용한다.
    /// 병합·이어 보기 문서는 컬럼 감지를 지원하지 않으므로 Err를 반환한다.
    pub fn get_columns_handle(&self, id: u32) -> Result<(Arc<LogFile>, ColumnsCache), String> {
        let files = self.files.lock().unwrap_or_else(|p| p.into_inner());
        let open_file = files
            .get(&id)
            .ok_or_else(|| format!("ID {id}에 해당하는 열린 파일을 찾을 수 없습니다."))?;
        match open_file.doc.as_file() {
            Some(f) => Ok((f.clone(), open_file.columns.clone())),
            None => Err(format!(
                "ID {id}는 {}라 이 동작을 지원하지 않습니다.",
                open_file.doc.kind_name()
            )),
        }
    }

    /// 파일을 닫고 취소 플래그를 설정한 뒤 맵에서 제거한다.
    /// 해당 파일에 연결된 모든 검색 세션도 취소하고 제거한다.
    pub fn close_file(&self, id: u32) {
        // 1. 파일 닫기, 인덱싱 취소, tail 핸들 회수 (join은 lock 밖에서 수행)
        let (tail_handle, remote_hosts) = {
            let mut files = self.files.lock().unwrap_or_else(|p| p.into_inner());
            let mut tail = None;
            let mut remote_hosts = Vec::new();
            if let Some(open_file) = files.remove(&id) {
                open_file.cancel.store(true, Ordering::Relaxed);
                match &open_file.doc {
                    // 이어 보기는 멤버마다 잡은 호스트 참조를 모두 돌려준다
                    Doc::Concat(c) => remote_hosts = c.remote_hosts.clone(),
                    _ => {
                        if let Some(host) = crate::remote::remote_host_of_path(&open_file.path) {
                            remote_hosts.push(host);
                        }
                    }
                }
                tail = open_file.tail;
            }
            (tail, remote_hosts)
        };
        if let Some(handle) = tail_handle {
            handle.stop.store(true, Ordering::Relaxed);
            let _ = handle.wake.send(TailLoopMsg::Stop);
            let _ = handle.thread.join();
        }

        // 원격(sftp://) 멤버가 잡은 SFTP 연결 참조를 모두 반환한다
        for host in remote_hosts {
            self.remote_pool.release(&host);
        }

        // 2. 해당 파일의 활성 검색 세션 모두 취소 및 제거
        let mut searches = self.searches.lock().unwrap_or_else(|p| p.into_inner());
        searches.retain(|_, s| {
            if s.file_id == id {
                s.cancel.store(true, Ordering::Relaxed);
                false
            } else {
                true
            }
        });
        drop(searches);

        // 3. 해당 파일의 활성 필터도 취소 및 제거
        let mut filters = self.filters.lock().unwrap_or_else(|p| p.into_inner());
        filters.retain(|_, f| {
            if f.file_id == id {
                f.cancel.store(true, Ordering::Relaxed);
                false
            } else {
                true
            }
        });
        drop(filters);

        // 4. 해당 파일의 개요 작업도 취소하고 저장된 결과를 제거한다
        if let Some(job) = self
            .overviews
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&id)
        {
            job.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// 현재 열려 있는 파일 수를 반환한다.
    pub fn file_count(&self) -> usize {
        let files = self.files.lock().unwrap_or_else(|p| p.into_inner());
        files.len()
    }

    /// 새 검색 상태를 등록한다.
    /// 대상 파일이 아직 열려 있어야 하며, 같은 file_id를 가진 이전 검색 세션은
    /// 취소하고 맵에서 제거한다. 파일이 없으면 Err를 반환하고 아무것도 등록하지 않는다.
    pub fn insert_search(
        &self,
        file_id: u32,
        cancel: Arc<AtomicBool>,
        results: Arc<RwLock<Vec<u64>>>,
        done: Arc<AtomicBool>,
        capped: Arc<AtomicBool>,
    ) -> Result<Arc<SearchState>, String> {
        // files를 먼저 확인해 파일이 닫힌 뒤의 검색 등록(스레드 누수)을 막는다.
        // 락은 중첩하지 않고 순차 획득하므로 데드락이 없다.
        {
            let files = self.files.lock().unwrap_or_else(|p| p.into_inner());
            if !files.contains_key(&file_id) {
                return Err(format!(
                    "ID {file_id}에 해당하는 열린 파일을 찾을 수 없습니다."
                ));
            }
        }

        let mut searches = self.searches.lock().unwrap_or_else(|p| p.into_inner());

        // 동일 파일의 기존 검색 자동 취소 및 제거
        searches.retain(|_, s| {
            if s.file_id == file_id {
                s.cancel.store(true, Ordering::Relaxed);
                false
            } else {
                true
            }
        });

        let id = self.next_search_id.fetch_add(1, Ordering::Relaxed);
        let search_state = Arc::new(SearchState {
            id,
            file_id,
            cancel,
            results,
            done,
            capped,
        });

        searches.insert(id, search_state.clone());
        Ok(search_state)
    }

    /// ID에 해당하는 검색 상태를 조회한다.
    pub fn get_search(&self, search_id: u32) -> Result<Arc<SearchState>, String> {
        let searches = self.searches.lock().unwrap_or_else(|p| p.into_inner());
        searches
            .get(&search_id)
            .cloned()
            .ok_or_else(|| format!("ID {}에 해당하는 검색 상태를 찾을 수 없습니다.", search_id))
    }

    /// 검색 작업을 취소한다.
    pub fn cancel_search(&self, search_id: u32) {
        let searches = self.searches.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(s) = searches.get(&search_id) {
            s.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// 현재 관리 중인 검색 세션 수를 반환한다.
    pub fn search_count(&self) -> usize {
        let searches = self.searches.lock().unwrap_or_else(|p| p.into_inner());
        searches.len()
    }

    /// 새 필터 상태를 등록한다.
    /// 대상 파일이 아직 열려 있어야 하며, 같은 file_id를 가진 이전 필터는
    /// 취소하고 맵에서 제거한다 (파일당 활성 필터는 하나).
    pub fn insert_filter(
        &self,
        file_id: u32,
        spec: FilterSpecDto,
        set: Arc<FilterSet>,
    ) -> Result<Arc<FilterState>, String> {
        {
            let files = self.files.lock().unwrap_or_else(|p| p.into_inner());
            if !files.contains_key(&file_id) {
                return Err(format!(
                    "ID {file_id}에 해당하는 열린 파일을 찾을 수 없습니다."
                ));
            }
        }

        let mut filters = self.filters.lock().unwrap_or_else(|p| p.into_inner());

        // 동일 파일의 기존 필터 자동 취소 및 제거
        filters.retain(|_, f| {
            if f.file_id == file_id {
                f.cancel.store(true, Ordering::Relaxed);
                false
            } else {
                true
            }
        });

        let id = self.next_filter_id.fetch_add(1, Ordering::Relaxed);
        let filter_state = Arc::new(FilterState {
            id,
            file_id,
            spec,
            set,
            lines: Arc::new(RwLock::new(LineSet::new())),
            done: Arc::new(AtomicBool::new(false)),
            capped: Arc::new(AtomicBool::new(false)),
            cancel: Arc::new(AtomicBool::new(false)),
        });

        filters.insert(id, filter_state.clone());
        Ok(filter_state)
    }

    /// ID에 해당하는 필터 상태를 조회한다.
    pub fn get_filter(&self, filter_id: u32) -> Result<Arc<FilterState>, String> {
        let filters = self.filters.lock().unwrap_or_else(|p| p.into_inner());
        filters
            .get(&filter_id)
            .cloned()
            .ok_or_else(|| format!("ID {}에 해당하는 필터 상태를 찾을 수 없습니다.", filter_id))
    }

    /// 필터 작업을 취소한다.
    pub fn cancel_filter(&self, filter_id: u32) {
        let filters = self.filters.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(f) = filters.get(&filter_id) {
            f.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// 파일의 개요 스캔 작업을 등록한다.
    /// 대상 파일이 아직 열려 있어야 하며, 같은 파일의 이전 작업은
    /// 취소하고 맵에서 제거한다. 파일이 없으면 Err를 반환한다.
    pub fn insert_overview(&self, file_id: u32) -> Result<Arc<OverviewJob>, String> {
        {
            let files = self.files.lock().unwrap_or_else(|p| p.into_inner());
            if !files.contains_key(&file_id) {
                return Err(format!(
                    "ID {file_id}에 해당하는 열린 파일을 찾을 수 없습니다."
                ));
            }
        }

        let mut overviews = self.overviews.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(old) = overviews.remove(&file_id) {
            old.cancel.store(true, Ordering::Relaxed);
        }
        let job = Arc::new(OverviewJob {
            file_id,
            cancel: Arc::new(AtomicBool::new(false)),
            result: Mutex::new(None),
        });
        overviews.insert(file_id, job.clone());
        Ok(job)
    }

    /// 파일의 개요 작업 상태를 반환한다 (없으면 None).
    pub fn get_overview(&self, file_id: u32) -> Option<Arc<OverviewJob>> {
        self.overviews
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&file_id)
            .cloned()
    }

    /// 파일의 진행 중인 개요 작업을 취소한다 (이미 끝났거나 없으면 아무것도 하지 않는다).
    pub fn cancel_overview(&self, file_id: u32) {
        if let Some(job) = self
            .overviews
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&file_id)
        {
            job.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// 새 목록 스트리밍 작업을 등록하고 (작업 ID, 취소 플래그)를 반환한다.
    pub fn insert_listing(&self) -> (u32, Arc<AtomicBool>) {
        let id = self.next_listing_id.fetch_add(1, Ordering::Relaxed);
        let cancel = Arc::new(AtomicBool::new(false));
        self.listings
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(id, cancel.clone());
        (id, cancel)
    }

    /// 목록 스트리밍 작업에 취소 플래그를 세운다. 이미 끝난 ID면 아무것도 하지 않는다.
    pub fn cancel_listing(&self, list_id: u32) {
        let listings = self.listings.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(c) = listings.get(&list_id) {
            c.store(true, Ordering::Relaxed);
        }
    }

    /// 목록 스트리밍 작업을 맵에서 제거한다 (작업 스레드가 종료 시 호출).
    pub fn remove_listing(&self, list_id: u32) {
        self.listings
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&list_id);
    }

    /// 현재 관리 중인 목록 스트리밍 작업 수를 반환한다.
    pub fn listing_count(&self) -> usize {
        self.listings
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .len()
    }

    /// 최근 파일 목록을 설정한다 (파일 열기 성공 시 갱신).
    pub fn set_recent_files(&self, list: Vec<String>) {
        *self.recent_files.lock().unwrap_or_else(|p| p.into_inner()) = list;
    }

    /// 최근 파일 목록을 반환한다 (최근 순).
    pub fn recent_files(&self) -> Vec<String> {
        self.recent_files
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Finder에서 연 파일 경로들을 대기 목록에 순서대로 추가한다 (프론트 준비 전 누적용).
    pub fn push_pending_open(&self, paths: Vec<String>) {
        self.pending_open
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .extend(paths);
    }

    /// 보관된 대기 경로 목록을 꺼내고 비운다.
    /// 호출 시점에 프론트 준비가 완료된 것으로 표시한다.
    pub fn take_pending_open(&self) -> Vec<String> {
        self.front_ready.store(true, Ordering::Relaxed);
        std::mem::take(&mut *self.pending_open.lock().unwrap_or_else(|p| p.into_inner()))
    }

    /// 터미널 명령의 열기 요청을 대기 목록에 추가한다 (프론트 준비 전 누적용).
    pub fn push_pending_requests(&self, requests: Vec<crate::cli::OpenRequestDto>) {
        self.pending_requests
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .extend(requests);
    }

    /// 보관된 열기 요청 목록을 꺼내고 비운다.
    /// take_pending_open과 함께 시작 시 1회 호출된다 (front_ready는 그쪽에서 세운다).
    pub fn take_pending_requests(&self) -> Vec<crate::cli::OpenRequestDto> {
        std::mem::take(
            &mut *self
                .pending_requests
                .lock()
                .unwrap_or_else(|p| p.into_inner()),
        )
    }

    /// 프론트가 준비 완료(take_pending_open 호출)했는지 반환한다.
    pub fn is_front_ready(&self) -> bool {
        self.front_ready.load(Ordering::Relaxed)
    }

    /// 현재 선택된 AWS 프로필을 반환한다 (None이면 기본 체인).
    pub fn s3_profile(&self) -> Option<String> {
        self.s3_profile
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 선택된 AWS 프로필을 갱신한다 (set_s3_profile이 설정 저장 후 호출).
    pub fn set_s3_profile(&self, profile: Option<String>) {
        *self.s3_profile.lock().unwrap_or_else(|p| p.into_inner()) = profile;
    }

    /// 열린 파일에 에이전트 세션을 연결한다 (열기 직후 1회).
    pub fn set_file_agent(&self, id: u32, agent: Arc<AgentSession>) {
        let mut files = self.files.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(f) = files.get_mut(&id) {
            f.agent = Some(agent);
        }
    }

    /// 파일의 에이전트 세션을 반환한다 (에이전트가 없거나 파일이 없으면 None).
    pub fn get_agent(&self, id: u32) -> Option<Arc<AgentSession>> {
        let files = self.files.lock().unwrap_or_else(|p| p.into_inner());
        files.get(&id).and_then(|f| f.agent.clone())
    }

    /// 에이전트 사용이 켜진 호스트 목록을 반환한다.
    pub fn agent_hosts(&self) -> Vec<String> {
        self.agent_hosts
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 에이전트 사용 호스트 목록을 갱신한다 (set_agent_enabled가 설정 저장 후 호출).
    pub fn set_agent_hosts(&self, hosts: Vec<String>) {
        *self.agent_hosts.lock().unwrap_or_else(|p| p.into_inner()) = hosts;
    }

    /// 해당 호스트에서 에이전트 사용이 켜져 있는지 반환한다.
    pub fn agent_enabled_for(&self, host: &str) -> bool {
        self.agent_hosts
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .any(|h| h == host)
    }

    /// 로컬 에이전트 바이너리 디렉터리를 반환한다 (리소스 agents/, 미설정이면 None).
    pub fn agent_dir(&self) -> Option<PathBuf> {
        self.agent_dir
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 로컬 에이전트 바이너리 디렉터리를 설정한다 (setup에서 1회).
    pub fn set_agent_dir(&self, dir: Option<PathBuf>) {
        *self.agent_dir.lock().unwrap_or_else(|p| p.into_inner()) = dir;
    }

    /// s3-connections.json 파일 경로를 반환한다 (미설정이면 None).
    pub fn s3_connections_path(&self) -> Option<PathBuf> {
        self.s3_connections_path
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// s3-connections.json 파일 경로를 설정한다 (setup에서 1회).
    pub fn set_s3_connections_path(&self, path: Option<PathBuf>) {
        *self
            .s3_connections_path
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = path;
    }

    /// 캐시된 S3 연결 자격 증명을 반환한다 (없으면 None).
    pub fn s3_creds_get(&self, id: &str) -> Option<S3StaticCreds> {
        self.s3_creds
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(id)
            .cloned()
    }

    /// S3 연결 자격 증명을 캐시에 넣는다.
    pub fn s3_creds_put(&self, creds: S3StaticCreds) {
        self.s3_creds
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(creds.id.clone(), creds);
    }

    /// 연결 저장/삭제 시 해당 id의 자격 증명 캐시를 버린다.
    pub fn s3_creds_remove(&self, id: &str) {
        self.s3_creds
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// insert_search의 파일 존재 확인을 통과시키기 위해 임시 LogFile을 등록한다.
    /// 반환된 경로는 테스트 끝에서 삭제해야 한다.
    fn insert_test_file(state: &AppState, id: u32) -> PathBuf {
        let path = crate::testutil::temp_log_path("state_test");
        std::fs::write(&path, b"x\n").expect("임시 파일 생성 실패");
        let log = Arc::new(LogFile::open(&path).expect("LogFile::open 실패"));
        state.files.lock().unwrap().insert(
            id,
            OpenFile {
                doc: Doc::File(log),
                cancel: Arc::new(AtomicBool::new(false)),
                path: path.clone(),
                tail: None,
                compressed: false,
                columns: Arc::new(Mutex::new(None)),
                agent: None,
            },
        );
        path
    }

    fn remove_test_file(path: &Path) {
        let _ = std::fs::remove_file(path);
    }

    /// 테스트용 include 규칙 하나짜리 FilterSpecDto를 만든다.
    fn dto_spec(pattern: &str) -> FilterSpecDto {
        FilterSpecDto {
            rules: vec![crate::commands::FilterRuleDto {
                pattern: pattern.to_string(),
                regex: false,
                case_sensitive: true,
                kind: "include".to_string(),
                enabled: true,
                color: "#ffffff".to_string(),
                field: None,
            }],
            combine: "or".to_string(),
            levels: Vec::new(),
        }
    }

    /// DTO를 거쳐 컴파일된 FilterSet을 만든다.
    fn compiled_set(pattern: &str) -> Arc<FilterSet> {
        let dto = dto_spec(pattern);
        let core = crate::commands::filter_spec_of(&dto).unwrap();
        Arc::new(FilterSet::new(&core, None).unwrap())
    }

    #[test]
    fn test_insert_filter_cancels_previous_same_file() {
        let state = AppState::default();
        let p1 = insert_test_file(&state, 1);
        let p2 = insert_test_file(&state, 2);

        let f1 = state
            .insert_filter(1, dto_spec("A"), compiled_set("A"))
            .unwrap();
        // 다른 파일의 필터는 영향받지 않아야 한다
        let fx = state
            .insert_filter(2, dto_spec("X"), compiled_set("X"))
            .unwrap();
        // 같은 파일의 새 필터 → 이전 필터 취소 및 제거
        let f2 = state
            .insert_filter(1, dto_spec("B"), compiled_set("B"))
            .unwrap();

        assert!(f1.cancel.load(Ordering::Relaxed));
        assert!(state.get_filter(f1.id).is_err());
        assert!(state.get_filter(f2.id).is_ok());
        assert!(state.get_filter(fx.id).is_ok());
        assert!(!fx.cancel.load(Ordering::Relaxed));

        // 닫히지 않은 파일이 없으면 등록 실패
        assert!(
            state
                .insert_filter(999, dto_spec("Z"), compiled_set("Z"))
                .is_err()
        );

        remove_test_file(&p1);
        remove_test_file(&p2);
    }

    #[test]
    fn test_close_file_cleans_filters() {
        let state = AppState::default();
        let p1 = insert_test_file(&state, 10);
        let p2 = insert_test_file(&state, 20);

        let f1 = state
            .insert_filter(10, dto_spec("A"), compiled_set("A"))
            .unwrap();
        let f2 = state
            .insert_filter(20, dto_spec("B"), compiled_set("B"))
            .unwrap();

        state.close_file(10);

        assert!(f1.cancel.load(Ordering::Relaxed));
        assert!(state.get_filter(f1.id).is_err());
        assert!(state.get_filter(f2.id).is_ok());
        assert!(!f2.cancel.load(Ordering::Relaxed));

        remove_test_file(&p1);
        remove_test_file(&p2);
    }

    #[test]
    fn test_filter_apply_appended_rejudges_last_line() {
        // 개행 없이 끝나는 마지막 줄: "c partial"
        let path = crate::testutil::temp_log_path("filter_tail");
        std::fs::write(&path, b"a ERROR x\nb\nc partial").expect("임시 파일 쓰기 실패");
        let file = Arc::new(LogFile::open(&path).expect("LogFile::open 실패"));
        file.build_index(&AtomicBool::new(false), &mut |_| {})
            .expect("인덱싱 실패");

        let st = Arc::new(FilterState {
            id: 1,
            file_id: 1,
            spec: dto_spec("ERROR"),
            set: compiled_set("ERROR"),
            lines: Arc::new(RwLock::new(LineSet::new())),
            done: Arc::new(AtomicBool::new(false)),
            capped: Arc::new(AtomicBool::new(false)),
            cancel: Arc::new(AtomicBool::new(false)),
        });

        // 초기 범위 [0,3) 판정 → "a ERROR x"만 통과 (줄 0)
        st.apply_appended(&file, 0, 3);
        assert_eq!(st.lines.read().unwrap().len(), 1);
        assert!(st.lines.read().unwrap().contains(0));

        // 마지막 미완성 줄에 이어쓰면 내용이 바뀐다: "c partial ERROR done"
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .expect("append 열기 실패");
            f.write_all(b" ERROR done\n").expect("append 쓰기 실패");
        }
        let outcome = file.refresh().expect("refresh 실패");
        let (old, new) = match outcome {
            riffle_core::RefreshOutcome::Appended {
                old_line_count,
                new_line_count,
                ..
            } => (old_line_count, new_line_count),
            other => panic!("Appended가 반환되어야 함: {other:?}"),
        };
        st.apply_appended(&file, old, new);

        // 줄 2("c partial ERROR done")가 새로 통과해야 한다
        let lines = st.lines.read().unwrap();
        assert_eq!(lines.len(), 2);
        assert!(lines.contains(0));
        assert!(lines.contains(2));
        drop(lines);

        remove_test_file(&path);
    }

    #[test]
    fn test_new_search_cancels_and_removes_previous_search() {
        let state = AppState::default();
        let p1 = insert_test_file(&state, 1);
        let p2 = insert_test_file(&state, 2);

        let cancel1 = Arc::new(AtomicBool::new(false));
        let results1 = Arc::new(RwLock::new(Vec::new()));
        let done1 = Arc::new(AtomicBool::new(false));
        let capped1 = Arc::new(AtomicBool::new(false));

        // 파일 1번에 대한 검색 1 등록
        let s1 = state
            .insert_search(
                1,
                cancel1.clone(),
                results1.clone(),
                done1.clone(),
                capped1.clone(),
            )
            .unwrap();
        assert_eq!(s1.id, 1);
        assert!(!cancel1.load(Ordering::Relaxed));
        assert!(state.get_search(1).is_ok());

        // 같은 파일(1번)에 대해 새 검색 2 등록 -> 이전 검색 1 취소 및 제거
        let cancel2 = Arc::new(AtomicBool::new(false));
        let results2 = Arc::new(RwLock::new(Vec::new()));
        let done2 = Arc::new(AtomicBool::new(false));
        let capped2 = Arc::new(AtomicBool::new(false));

        let s2 = state
            .insert_search(
                1,
                cancel2.clone(),
                results2.clone(),
                done2.clone(),
                capped2.clone(),
            )
            .unwrap();
        assert_eq!(s2.id, 2);
        assert!(cancel1.load(Ordering::Relaxed)); // 이전 검색 1 취소됨!
        assert!(!cancel2.load(Ordering::Relaxed));
        assert!(state.get_search(1).is_err()); // 이전 검색 1 제거됨!
        assert!(state.get_search(2).is_ok());

        // 다른 파일(2번)에 대해 새 검색 3 등록 -> 파일 1번의 검색 2는 영향 없음
        let cancel3 = Arc::new(AtomicBool::new(false));
        let results3 = Arc::new(RwLock::new(Vec::new()));
        let done3 = Arc::new(AtomicBool::new(false));
        let capped3 = Arc::new(AtomicBool::new(false));

        let s3 = state
            .insert_search(
                2,
                cancel3.clone(),
                results3.clone(),
                done3.clone(),
                capped3.clone(),
            )
            .unwrap();
        assert_eq!(s3.id, 3);
        assert!(!cancel2.load(Ordering::Relaxed));
        assert!(!cancel3.load(Ordering::Relaxed));
        assert_eq!(state.search_count(), 2);
        remove_test_file(&p1);
        remove_test_file(&p2);
    }

    #[test]
    fn test_close_file_cleans_up_searches() {
        let state = AppState::default();
        let p10 = insert_test_file(&state, 10);
        let p20 = insert_test_file(&state, 20);

        let cancel1 = Arc::new(AtomicBool::new(false));
        let cancel2 = Arc::new(AtomicBool::new(false));

        // 파일 10번에 검색 1 등록
        let s1 = state
            .insert_search(
                10,
                cancel1.clone(),
                Arc::new(RwLock::new(Vec::new())),
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(false)),
            )
            .unwrap();

        // 파일 20번에 검색 2 등록
        let s2 = state
            .insert_search(
                20,
                cancel2.clone(),
                Arc::new(RwLock::new(Vec::new())),
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(false)),
            )
            .unwrap();

        assert_eq!(state.search_count(), 2);

        // 파일 10번을 닫음 -> 검색 1만 취소되고 제거되어야 함
        state.close_file(10);

        assert!(cancel1.load(Ordering::Relaxed)); // 검색 1 취소됨
        assert!(!cancel2.load(Ordering::Relaxed)); // 검색 2 유지
        assert!(state.get_search(s1.id).is_err());
        assert!(state.get_search(s2.id).is_ok());
        assert_eq!(state.search_count(), 1);
        remove_test_file(&p10);
        remove_test_file(&p20);
    }

    #[test]
    fn test_insert_search_rejects_closed_file() {
        let state = AppState::default();
        // 파일이 등록되지 않은 ID로는 검색을 등록할 수 없다
        let result = state.insert_search(
            999,
            Arc::new(AtomicBool::new(false)),
            Arc::new(RwLock::new(Vec::new())),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        assert!(result.is_err());
        assert_eq!(state.search_count(), 0);
    }

    #[test]
    fn test_search_state_lifecycle() {
        let state = AppState::default();
        let p1 = insert_test_file(&state, 1);
        let p2 = insert_test_file(&state, 2);

        let cancel1 = Arc::new(AtomicBool::new(false));
        let results1 = Arc::new(RwLock::new(Vec::new()));
        let done1 = Arc::new(AtomicBool::new(false));
        let capped1 = Arc::new(AtomicBool::new(false));

        // 1. 파일 1번에 대한 검색 1 등록
        let s1 = state
            .insert_search(
                1,
                cancel1.clone(),
                results1.clone(),
                done1.clone(),
                capped1.clone(),
            )
            .unwrap();
        assert_eq!(s1.id, 1);
        assert_eq!(s1.file_id, 1);
        assert_eq!(state.search_count(), 1);
        assert!(!cancel1.load(Ordering::Relaxed));

        // 2. 다른 파일(2번)에 대한 검색 2 등록 -> 검색 1은 취소되지 않아야 함
        let cancel2 = Arc::new(AtomicBool::new(false));
        let results2 = Arc::new(RwLock::new(Vec::new()));
        let done2 = Arc::new(AtomicBool::new(false));
        let capped2 = Arc::new(AtomicBool::new(false));

        let s2 = state
            .insert_search(
                2,
                cancel2.clone(),
                results2.clone(),
                done2.clone(),
                capped2.clone(),
            )
            .unwrap();
        assert_eq!(s2.id, 2);
        assert_eq!(state.search_count(), 2);
        assert!(!cancel1.load(Ordering::Relaxed));
        assert!(!cancel2.load(Ordering::Relaxed));

        // 3. 파일 1번에 대한 새 검색 3 등록 -> 파일 1번의 검색 1은 자동 취소 및 제거
        let cancel3 = Arc::new(AtomicBool::new(false));
        let results3 = Arc::new(RwLock::new(Vec::new()));
        let done3 = Arc::new(AtomicBool::new(false));
        let capped3 = Arc::new(AtomicBool::new(false));

        let s3 = state
            .insert_search(
                1,
                cancel3.clone(),
                results3.clone(),
                done3.clone(),
                capped3.clone(),
            )
            .unwrap();
        assert_eq!(s3.id, 3);
        assert_eq!(state.search_count(), 2); // s1 제거, s2와 s3 존재
        assert!(cancel1.load(Ordering::Relaxed)); // s1 취소됨!
        assert!(!cancel2.load(Ordering::Relaxed));
        assert!(!cancel3.load(Ordering::Relaxed));

        // 검색 조회 검증
        assert!(state.get_search(s1.id).is_err());
        assert!(state.get_search(s2.id).is_ok());
        assert!(state.get_search(s3.id).is_ok());

        // 4. cancel_search 직접 호출 검증
        state.cancel_search(s2.id);
        assert!(cancel2.load(Ordering::Relaxed));

        // 5. 파일 1번 close_file 호출 시 연결된 s3 정리 검증
        state.close_file(1);
        assert!(cancel3.load(Ordering::Relaxed)); // s3 취소됨!
        assert_eq!(state.search_count(), 1); // s2만 남음
        assert!(state.get_search(s3.id).is_err());
        remove_test_file(&p1);
        remove_test_file(&p2);
    }

    #[test]
    fn test_listing_lifecycle() {
        let state = AppState::default();

        // 등록 → 취소 플래그 공유 확인
        let (id1, cancel1) = state.insert_listing();
        let (id2, _cancel2) = state.insert_listing();
        assert_ne!(id1, id2);
        assert_eq!(state.listing_count(), 2);
        assert!(!cancel1.load(Ordering::Relaxed));

        // 취소는 등록된 플래그에 반영되고 다른 작업에는 영향이 없다
        state.cancel_listing(id1);
        assert!(cancel1.load(Ordering::Relaxed));

        // 끝난 작업 제거 후에는 취소가 무시된다
        state.remove_listing(id1);
        state.cancel_listing(id1);
        assert_eq!(state.listing_count(), 1);

        // 없는 ID 취소도 무시된다 (패닉 없음)
        state.cancel_listing(999);
        state.remove_listing(id2);
        assert_eq!(state.listing_count(), 0);
    }

    #[test]
    fn test_pending_open_take_once() {
        let state = AppState::default();

        // 비어 있으면 빈 목록
        assert!(state.take_pending_open().is_empty());

        // 설정 후 take하면 경로 목록이 반환되고 비워진다
        state.push_pending_open(vec!["/tmp/a.log".to_string()]);
        assert_eq!(state.take_pending_open(), vec!["/tmp/a.log".to_string()]);
        assert!(state.take_pending_open().is_empty());

        // 여러 번 추가하면 순서대로 모두 누적된다
        state.push_pending_open(vec!["/tmp/a.log".to_string(), "/tmp/b.log".to_string()]);
        state.push_pending_open(vec!["/tmp/c.log".to_string()]);
        assert_eq!(
            state.take_pending_open(),
            vec![
                "/tmp/a.log".to_string(),
                "/tmp/b.log".to_string(),
                "/tmp/c.log".to_string(),
            ]
        );
    }
}
