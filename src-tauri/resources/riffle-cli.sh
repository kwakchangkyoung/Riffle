#!/bin/sh
# Riffle 터미널 명령 — 터미널에서 로그 파일·glob 패턴·표준 입력을 Riffle 앱으로 연다.
#
#   riffle app.log                파일을 연다
#   riffle test_log_202612*       셸이 펼친 파일들을 이어 보기 탭 하나로 연다
#   riffle 'test_log_202612*'     따옴표로 감싼 패턴은 앱이 직접 펼쳐 연다
#   grep foo *.log | riffle       표준 입력을 파일로 저장해 연다
#
# 수만 개의 인자가 ARG_MAX(약 1MB)를 넘지 않게, 열 대상은 목록 파일
# (*.riffle-list)에 써서 그 파일 하나만 앱에 전달한다. 앱은 목록 파일을
# 읽고 삭제한다 (src-tauri/src/cli.rs 참조).
#
# 환경 변수:
#   RIFFLE_APP       앱 번들 경로 (기본 /Applications/Riffle.app, 설치 래퍼가 설정)
#   RIFFLE_OPEN_CMD  앱을 여는 명령 (기본 open — 테스트에서 가짜 명령으로 교체)

set -u

APP="${RIFFLE_APP:-/Applications/Riffle.app}"
OPEN_CMD="${RIFFLE_OPEN_CMD:-open}"
CACHE_DIR="$HOME/Library/Caches/com.gajago.riffle/cli"
LIST_HEADER="# riffle-open v1"
TAB='	'
NL='
'

usage() {
    cat <<'EOF'
사용법: riffle <파일 또는 패턴>...
        명령 | riffle            표준 입력을 저장해 연다
        riffle -                 표준 입력을 저장해 연다

예:
  riffle app.log                     파일을 연다
  riffle test_log_202612*            셸이 펼친 파일들을 이어 보기로 연다
  riffle 'test_log_202612*'          따옴표 패턴은 앱이 펼쳐 이어 보기로 연다
  grep foo *.log | riffle            grep 출력을 파일로 저장해 연다
EOF
}

# 인자 없음: stdin이 파이프면 저장 후 열고, TTY면 사용법만 출력한다.
if [ $# -eq 0 ]; then
    if [ -t 0 ]; then
        usage
        exit 0
    fi
    set -- -
fi

for arg do
    case "$arg" in
        -h | --help)
            usage
            exit 0
            ;;
    esac
done

mkdir -p "$CACHE_DIR" || {
    echo "riffle: 캐시 디렉터리를 만들 수 없습니다: $CACHE_DIR" >&2
    exit 1
}
# 지난 실행의 7일 이상 된 임시 파일을 정리한다.
find "$CACHE_DIR" \( -name 'stdin-*.log' -o -name '*.riffle-list' \) -mtime +7 -delete 2>/dev/null

STAMP="$(date +%Y%m%d-%H%M%S)"
LIST_FILE="$CACHE_DIR/open-$STAMP-$$.riffle-list"
stdin_taken=0

printf '%s\n' "$LIST_HEADER" >"$LIST_FILE" || {
    echo "riffle: 목록 파일을 쓸 수 없습니다: $LIST_FILE" >&2
    exit 1
}

# 인자 수가 수만 개일 수 있으므로 루프 안에서 서브셸·문자열 누적 없이
# 각 항목을 목록 파일에 바로 쓴다. 오류로 중간에 나가도 목록 파일은
# 앱에 전달되지 않고 정리 스캔에서 지워진다.
{
    for arg do
        case "$arg" in
            *"$TAB"* | *"$NL"*)
                echo "riffle: 탭/개행이 포함된 경로는 지원하지 않습니다: $arg" >&2
                exit 1
                ;;
        esac
        case "$arg" in
            -)
                if [ "$stdin_taken" -eq 1 ]; then
                    echo "riffle: 표준 입력은 한 번만 지정할 수 있습니다" >&2
                    exit 1
                fi
                stdin_taken=1
                stdin_file="$CACHE_DIR/stdin-$STAMP.log"
                [ -e "$stdin_file" ] && stdin_file="$CACHE_DIR/stdin-$STAMP-$$.log"
                if ! cat >"$stdin_file"; then
                    echo "riffle: 표준 입력을 저장할 수 없습니다: $stdin_file" >&2
                    exit 1
                fi
                printf 'path\t%s\n' "$stdin_file"
                ;;
            *)
                # 따옴표 안의 ~ 는 셸이 펼치지 않으므로 여기서 홈으로 바꾼다
                p="$arg"
                case "$p" in
                    "~") p="$HOME" ;;
                    "~/"*) p="$HOME/${p#"~/"}" ;;
                esac
                if [ -d "$p" ]; then
                    echo "riffle: 디렉터리는 열 수 없습니다: $arg" >&2
                    exit 1
                elif [ -f "$p" ]; then
                    kind="path"
                elif [ -e "$p" ]; then
                    echo "riffle: 일반 파일이 아닙니다: $arg" >&2
                    exit 1
                else
                    case "$p" in
                        *\** | *\?* | *\[*)
                            # 셸이 펼치지 못한(따옴표) 패턴은 앱이 직접 펼친다
                            kind="pattern"
                            ;;
                        *)
                            echo "riffle: 파일을 찾을 수 없습니다: $arg" >&2
                            exit 1
                            ;;
                    esac
                fi
                # 상대 경로·패턴은 현재 디렉터리 기준 절대화한다
                case "$p" in
                    /*) abs="$p" ;;
                    *) abs="$PWD/${p#./}" ;;
                esac
                printf '%s\t%s\n' "$kind" "$abs"
                ;;
        esac
    done
} >>"$LIST_FILE"

"$OPEN_CMD" -a "$APP" "$LIST_FILE"
