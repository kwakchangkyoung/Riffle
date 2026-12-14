// 터미널 명령 `riffle` 지원:
// - resources/riffle-cli.sh 가 쓰는 .riffle-list 목록 파일 파서
// - "터미널 명령 설치…" 메뉴가 호출하는 install_cli 커맨드(/usr/local/bin/riffle 래퍼 생성)

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager};

/// 목록 파일 확장자 — 이 확장자의 파일이 열기 이벤트로 들어오면
/// 일반 파일이 아니라 열기 요청 목록으로 해석한다.
pub const OPEN_LIST_EXT: &str = ".riffle-list";

/// 목록 파일 첫 줄 (resources/riffle-cli.sh 와 동일해야 한다)
const LIST_HEADER: &str = "# riffle-open v1";

/// CLI가 요청한 열기 한 건 — 프론트 "open-request" 이벤트 페이로드.
/// paths 가 있으면 그 경로들을(2개 이상이면 이어 보기), pattern 이 있으면
/// 패턴으로 펼쳐 이어 보기로 연다.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenRequestDto {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paths: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
}

/// 경로가 .riffle-list 목록 파일인지 반환한다.
pub fn is_open_list(path: &str) -> bool {
    path.ends_with(OPEN_LIST_EXT)
}

/// 목록 파일을 읽어 파싱하고 파일을 지운다.
/// 열기 요청 목록을 반환한다 (연속한 path 줄은 한 요청으로 묶고
/// pattern 줄은 각각 별도 요청이어서 목록 안 순서가 유지된다).
pub fn read_open_list(path: &Path) -> Result<Vec<OpenRequestDto>, String> {
    let content = std::fs::read_to_string(path).map_err(|e| format!("목록 파일 읽기 실패: {e}"))?;
    // 읽은 뒤에는 성공·실패와 무관하게 정리한다 (앱이 목록 파일을 소유)
    let _ = std::fs::remove_file(path);
    parse_open_list(&content)
}

/// 목록 파일 내용을 열기 요청 목록으로 파싱한다.
/// 형식: 첫 줄 "# riffle-open v1", 이후 "path\t<절대경로>" 또는
/// "pattern\t<절대 패턴>" 줄. 빈 줄과 '#' 주석 줄은 건너뛴다.
fn parse_open_list(content: &str) -> Result<Vec<OpenRequestDto>, String> {
    let mut lines = content.lines();
    match lines.next() {
        Some(header) if header == LIST_HEADER => {}
        _ => return Err("riffle 목록 파일이 아닙니다".to_string()),
    }
    let mut requests: Vec<OpenRequestDto> = Vec::new();
    let mut paths: Vec<String> = Vec::new();
    for (i, line) in lines.enumerate() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line_no = i + 2;
        let Some((kind, value)) = line.split_once('\t') else {
            return Err(format!("목록 파일 {line_no}번째 줄 형식이 잘못되었습니다"));
        };
        if value.is_empty() || !value.starts_with('/') || value.contains(['\t', '\n']) {
            return Err(format!(
                "목록 파일 {line_no}번째 줄의 경로가 올바르지 않습니다"
            ));
        }
        match kind {
            "path" => paths.push(value.to_string()),
            "pattern" => {
                flush_paths(&mut paths, &mut requests);
                requests.push(OpenRequestDto {
                    paths: None,
                    pattern: Some(value.to_string()),
                });
            }
            _ => {
                return Err(format!(
                    "목록 파일 {line_no}번째 줄의 종류가 잘못되었습니다: {kind}"
                ));
            }
        }
    }
    flush_paths(&mut paths, &mut requests);
    Ok(requests)
}

/// 누적된 path 줄들을 하나의 open-request로 밀어낸다.
fn flush_paths(paths: &mut Vec<String>, requests: &mut Vec<OpenRequestDto>) {
    if !paths.is_empty() {
        requests.push(OpenRequestDto {
            paths: Some(std::mem::take(paths)),
            pattern: None,
        });
    }
}

/// 셸 문자열을 작은따옴표로 안전하게 인용한다.
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// /usr/local/bin/riffle 에 설치할 래퍼 스크립트 내용을 만든다.
/// 번들 안 리소스의 실행 권한에 의존하지 않도록 /bin/sh 로 직접 실행한다.
fn wrapper_content(app_path: &str, script_path: &str) -> String {
    format!(
        "#!/bin/sh\n\
         # Riffle 터미널 명령 (앱의 \"터미널 명령 설치…\"가 생성)\n\
         RIFFLE_APP={} exec /bin/sh {} \"$@\"\n",
        sh_quote(app_path),
        sh_quote(script_path)
    )
}

/// 번들/개발 빌드에서 riffle-cli.sh 리소스 경로를 찾는다.
fn find_cli_script(app: &AppHandle) -> Result<PathBuf, String> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(dir) = app.path().resource_dir() {
        // 번들: resources/ 하위 경로가 유지되며 Contents/Resources/resources/ 아래 놓인다
        candidates.push(dir.join("resources").join("riffle-cli.sh"));
        candidates.push(dir.join("riffle-cli.sh"));
    }
    // 개발 빌드: 리소스 디렉터리가 없으므로 소스 트리에서 찾는다
    candidates.push(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("resources")
            .join("riffle-cli.sh"),
    );
    candidates
        .into_iter()
        .find(|p| p.is_file())
        .ok_or_else(|| "riffle-cli.sh 리소스를 찾을 수 없습니다".to_string())
}

/// 리소스 디렉터리에서 .app 번들 경로를 역산한다. 번들이 아니면 설치 경로를 쓴다.
fn find_app_bundle(app: &AppHandle) -> String {
    if let Ok(dir) = app.path().resource_dir() {
        for ancestor in dir.ancestors() {
            if ancestor.extension().is_some_and(|e| e == "app") {
                return ancestor.to_string_lossy().into_owned();
            }
        }
    }
    "/Applications/Riffle.app".to_string()
}

/// "터미널 명령 설치…" — /usr/local/bin/riffle 래퍼를 설치한다.
/// 쓰기 가능하면 직접 쓰고, 아니면 osascript 관리자 권한 프롬프트로 설치한다.
/// 반환값은 프론트에 표시할 안내 문구다.
#[tauri::command]
pub fn install_cli(app: AppHandle) -> Result<String, String> {
    let script_path = find_cli_script(&app)?;
    let app_path = find_app_bundle(&app);
    let wrapper = wrapper_content(&app_path, &script_path.to_string_lossy());

    const TARGET: &str = "/usr/local/bin/riffle";
    let ok_message =
        "터미널에서 riffle 명령을 쓸 수 있습니다 — 예: riffle ~/Downloads/test_log_202612*";

    // /usr/local/bin이 쓰기 가능하면 관리자 권한 없이 바로 설치한다.
    if std::fs::write(TARGET, &wrapper).is_ok() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(TARGET, std::fs::Permissions::from_mode(0o755));
        }
        return Ok(ok_message.to_string());
    }

    // 관리자 권한 경로: 래퍼를 임시 파일에 써 두고 복사 명령만 권한 상승한다.
    // (임시 파일 경로를 sh 인용해 넘기므로 래퍼 내용의 인용 문제는 없다)
    let tmp = std::env::temp_dir().join(format!("riffle-cli-{}.sh", std::process::id()));
    std::fs::write(&tmp, &wrapper).map_err(|e| format!("임시 파일 쓰기 실패: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644));
    }
    let tmp_quoted = tmp.to_string_lossy().replace('\'', "'\\''");
    let shell_cmd =
        format!("mkdir -p /usr/local/bin && cp '{tmp_quoted}' '{TARGET}' && chmod 755 '{TARGET}'");
    // AppleScript 문자열 안에서 역슬래시와 큰따옴표를 이스케이프한다.
    let as_arg = shell_cmd.replace('\\', "\\\\").replace('"', "\\\"");
    let output = std::process::Command::new("osascript")
        .arg("-e")
        .arg(format!(
            "do shell script \"{as_arg}\" with administrator privileges"
        ))
        .output();
    let _ = std::fs::remove_file(&tmp);
    match output {
        Ok(out) if out.status.success() => Ok(ok_message.to_string()),
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            if stderr.contains("User canceled") || stderr.contains("취소") {
                Err("설치가 취소되었습니다".to_string())
            } else {
                Err(format!(
                    "터미널 명령 설치에 실패했습니다: {}",
                    stderr.trim()
                ))
            }
        }
        Err(e) => Err(format!("osascript 실행 실패: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_open_list_paths_and_patterns() {
        let content = "# riffle-open v1\n\
                       path\t/var/log/a.log\n\
                       path\t/var/log/b.log\n\
                       pattern\t/var/log/test_*\n\
                       path\t/var/log/c.log\n";
        let reqs = parse_open_list(content).unwrap();
        assert_eq!(reqs.len(), 3);
        assert_eq!(
            reqs[0].paths,
            Some(vec![
                "/var/log/a.log".to_string(),
                "/var/log/b.log".to_string()
            ])
        );
        assert_eq!(reqs[1].pattern, Some("/var/log/test_*".to_string()));
        assert_eq!(reqs[2].paths, Some(vec!["/var/log/c.log".to_string()]));
    }

    #[test]
    fn test_parse_open_list_skips_comments_and_blank() {
        let content = "# riffle-open v1\n\n# 설명 줄\npath\t/tmp/a.log\n";
        let reqs = parse_open_list(content).unwrap();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].paths, Some(vec!["/tmp/a.log".to_string()]));
    }

    #[test]
    fn test_parse_open_list_bad_header() {
        assert!(parse_open_list("path\t/tmp/a.log").is_err());
        assert!(parse_open_list("").is_err());
    }

    #[test]
    fn test_parse_open_list_bad_lines() {
        // 탭 없는 줄, 상대 경로, 알 수 없는 종류는 모두 오류다.
        assert!(parse_open_list("# riffle-open v1\npath /tmp/a").is_err());
        assert!(parse_open_list("# riffle-open v1\npath\trel/a.log").is_err());
        assert!(parse_open_list("# riffle-open v1\nfoo\t/tmp/a").is_err());
        assert!(parse_open_list("# riffle-open v1\npath\t").is_err());
    }

    #[test]
    fn test_is_open_list() {
        assert!(is_open_list("/tmp/open-1-2.riffle-list"));
        assert!(!is_open_list("/tmp/a.log"));
        assert!(!is_open_list("/tmp/riffle-list"));
    }

    #[test]
    fn test_wrapper_content_simple() {
        let w = wrapper_content(
            "/Applications/Riffle.app",
            "/Applications/Riffle.app/Contents/Resources/resources/riffle-cli.sh",
        );
        assert!(w.starts_with("#!/bin/sh\n"));
        assert!(w.contains("RIFFLE_APP='/Applications/Riffle.app'"));
        assert!(w.contains(
            "/bin/sh '/Applications/Riffle.app/Contents/Resources/resources/riffle-cli.sh' \"$@\""
        ));
    }

    #[test]
    fn test_wrapper_content_quotes_paths() {
        let w = wrapper_content(
            "/Users/a b/My App.app",
            "/Users/a b/My App.app/Contents/Resources/riffle-cli.sh",
        );
        assert!(w.contains("RIFFLE_APP='/Users/a b/My App.app'"));
        let w2 = wrapper_content("/tmp/it's.app", "/tmp/it's.sh");
        assert!(w2.contains("/tmp/it'\\''s.app"));
    }

    #[test]
    fn test_sh_quote() {
        assert_eq!(sh_quote("abc"), "'abc'");
        assert_eq!(sh_quote("a b"), "'a b'");
        assert_eq!(sh_quote("it's"), "'it'\\''s'");
    }
}

/// 목록 파일 스크립트(riffle-cli.sh) 통합 테스트 — RIFFLE_OPEN_CMD 가짜
/// 명령으로 앱 호출 인자를 기록해 스크립트 동작을 검증한다.
#[cfg(all(test, unix))]
mod script_tests {
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// RAII 임시 디렉터리 (drop 시 삭제).
    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new() -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("riffle_cli_test_{}_{}", std::process::id(), id));
            std::fs::create_dir_all(&path).unwrap();
            TempDir { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    /// 스크립트를 지정 HOME/작업 디렉터리로 실행하고 (종료 코드, stderr) 를 돌려준다.
    /// 마지막으로 기록된 "open" 호출의 목록 파일 경로도 함께 반환한다.
    struct Harness {
        dir: TempDir,
        home: PathBuf,
        cwd: PathBuf,
        record: PathBuf,
    }

    impl Harness {
        fn new() -> Self {
            let dir = TempDir::new();
            let home = dir.path.join("home");
            let cwd = dir.path.join("cwd");
            std::fs::create_dir_all(&home).unwrap();
            std::fs::create_dir_all(&cwd).unwrap();
            // 가짜 open 명령: 마지막 인자(목록 파일)를 record 파일에 쓴다
            let record = dir.path.join("record.txt");
            let fake = dir.path.join("fake-open.sh");
            std::fs::write(
                &fake,
                format!(
                    "#!/bin/sh\nfor last do :; done\nprintf '%s' \"$last\" > '{}'\n",
                    record.display()
                ),
            )
            .unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
            Self {
                dir,
                home,
                cwd,
                record,
            }
        }

        fn run(&self, args: &[String], stdin: Option<&[u8]>) -> (i32, String, Option<String>) {
            let fake = self.dir.path.join("fake-open.sh");
            let mut cmd = Command::new("/bin/sh");
            cmd.arg(script_path())
                .args(args)
                .current_dir(&self.cwd)
                .env("HOME", &self.home)
                .env("RIFFLE_OPEN_CMD", &fake)
                .stdin(if stdin.is_some() {
                    std::process::Stdio::piped()
                } else {
                    std::process::Stdio::null()
                })
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::piped());
            let mut child = cmd.spawn().unwrap();
            if let Some(data) = stdin {
                child.stdin.take().unwrap().write_all(data).unwrap();
            }
            let out = child.wait_with_output().unwrap();
            let recorded = std::fs::read_to_string(&self.record).ok();
            (
                out.status.code().unwrap_or(-1),
                String::from_utf8_lossy(&out.stderr).into_owned(),
                recorded,
            )
        }

        fn touch(&self, rel: &str) {
            std::fs::write(self.cwd.join(rel), "x\n").unwrap();
        }
    }

    fn script_path() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("resources")
            .join("riffle-cli.sh")
    }

    fn read_list(recorded: &Option<String>) -> String {
        let p = recorded.as_ref().expect("open 호출이 기록되지 않음");
        assert!(p.ends_with(".riffle-list"));
        std::fs::read_to_string(p).unwrap()
    }

    #[test]
    fn test_script_multiple_files() {
        let h = Harness::new();
        h.touch("b.log");
        h.touch("a.log");
        let (code, _, rec) = h.run(&["b.log".into(), "a.log".into()], None);
        assert_eq!(code, 0);
        let list = read_list(&rec);
        // 스크립트의 $PWD는 물리 경로라 /var→/private/var 심볼링크가 풀린다
        let cwd = std::fs::canonicalize(&h.cwd).unwrap();
        let cwd = cwd.display().to_string();
        assert_eq!(
            list,
            format!("# riffle-open v1\npath\t{cwd}/b.log\npath\t{cwd}/a.log\n")
        );
    }

    #[test]
    fn test_script_relative_pattern_becomes_absolute() {
        let h = Harness::new();
        let (code, _, rec) = h.run(&["test_log_2026*".to_string()], None);
        assert_eq!(code, 0);
        let list = read_list(&rec);
        let cwd = std::fs::canonicalize(&h.cwd).unwrap();
        assert_eq!(
            list,
            format!(
                "# riffle-open v1\npattern\t{}/test_log_2026*\n",
                cwd.display()
            )
        );
    }

    #[test]
    fn test_script_pattern_with_wildcard_in_middle() {
        // 와일드카드가 끝이 아닌 중간에 있어도 패턴으로 인식해야 한다
        let h = Harness::new();
        let (code, err, rec) = h.run(&["test_*.log".to_string()], None);
        assert_eq!(code, 0, "stderr: {err}");
        let list = read_list(&rec);
        let cwd = std::fs::canonicalize(&h.cwd).unwrap();
        assert_eq!(
            list,
            format!("# riffle-open v1\npattern\t{}/test_*.log\n", cwd.display())
        );
    }

    #[test]
    fn test_script_quoted_tilde_expands_to_home() {
        // 따옴표 안의 ~ 는 셸이 펼치지 않으므로 스크립트가 HOME 으로 바꾼다
        let h = Harness::new();
        std::fs::write(h.home.join("a.log"), "x\n").unwrap();
        let home = h.home.display().to_string();
        let (code, err, rec) = h.run(&["~/test_log_*".into(), "~/a.log".into()], None);
        assert_eq!(code, 0, "stderr: {err}");
        let list = read_list(&rec);
        assert_eq!(
            list,
            format!("# riffle-open v1\npattern\t{home}/test_log_*\npath\t{home}/a.log\n")
        );
    }

    #[test]
    fn test_script_missing_file_errors() {
        let h = Harness::new();
        let (code, err, rec) = h.run(&["no_such.log".to_string()], None);
        assert_eq!(code, 1);
        assert!(err.contains("파일을 찾을 수 없습니다"), "stderr: {err}");
        assert!(rec.is_none());
    }

    #[test]
    fn test_script_directory_errors() {
        let h = Harness::new();
        std::fs::create_dir(h.cwd.join("dir")).unwrap();
        let (code, err, _) = h.run(&["dir".to_string()], None);
        assert_eq!(code, 1);
        assert!(err.contains("디렉터리"), "stderr: {err}");
    }

    #[test]
    fn test_script_stdin() {
        let h = Harness::new();
        let (code, _, rec) = h.run(&["-".to_string()], Some(b"line1\nline2\n"));
        assert_eq!(code, 0);
        let list = read_list(&rec);
        let line = list.lines().nth(1).unwrap();
        let saved = line.strip_prefix("path\t").unwrap();
        assert!(saved.contains("stdin-"), "path: {saved}");
        assert_eq!(std::fs::read(saved).unwrap(), b"line1\nline2\n");
    }

    #[test]
    fn test_script_stdin_pipe_no_args() {
        let h = Harness::new();
        let (code, _, rec) = h.run(&[], Some(b"piped\n"));
        assert_eq!(code, 0);
        let list = read_list(&rec);
        assert!(list.contains("path\t"));
    }

    #[test]
    fn test_script_many_paths_no_arg_max() {
        let h = Harness::new();
        // 12,000개 파일 인자 — ARG_MAX(약 1MB)를 넘기 전에 목록 파일로 전달되는지 확인
        let mut args: Vec<String> = Vec::new();
        for i in 0..12_000 {
            let name = format!("f{i:05}.log");
            h.touch(&name);
            args.push(name);
        }
        let (code, err, rec) = h.run(&args, None);
        assert_eq!(code, 0, "stderr: {err}");
        let list = read_list(&rec);
        assert_eq!(list.lines().count(), 12_001);
    }
}
