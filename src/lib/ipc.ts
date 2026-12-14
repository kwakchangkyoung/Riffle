import { Channel, invoke } from "@tauri-apps/api/core";

/** 파일을 연 소스 종류 ("merge"는 병합 가상 뷰, "concat"은 이어 보기 가상 뷰) */
export type FileSource = "local" | "sftp" | "s3" | "merge" | "concat";

export interface FileInfo {
    id: number;
    path: string;
    size: number;
    compressed: boolean;
    /** 원격 파일 여부 (path는 "sftp://host/path" 또는 "s3://bucket/key" 형태) */
    remote: boolean;
    /** 파일 소스 종류 */
    source: FileSource;
    /** 서버 측 에이전트로 인덱싱·검색·필터를 처리 중인지 여부 (sftp 파일만) */
    agent: boolean;
    /** 저장된 S3 연결로 연 파일의 연결 이름 (그 외 null) */
    s3ConnectionName: string | null;
}

export interface IndexProgress {
    indexedBytes: number;
    totalBytes: number;
    lineCount: number;
    done: boolean;
    contentBytes: number;
    decompressing: boolean;
    error: string | null;
    /** 에이전트를 쓰지 못해 일반 방식으로 폴백할 때의 안내 문구 (한 번만 채워 보낸다) */
    notice?: string | null;
    /** 이어 보기 전용: 처리를 끝낸 멤버 수 */
    doneMembers?: number;
    /** 이어 보기 전용: 전체 멤버 수 */
    totalMembers?: number;
}

export interface QueryOptions {
    query: string;
    regex: boolean;
    caseSensitive: boolean;
}

// ===== 다중 필터 (Phase 10) =====

export type RuleKind = "include" | "exclude";
export type LevelName = "error" | "warn" | "info" | "debug" | "trace";
export type FilterCombine = "and" | "or";

export interface FilterRule {
    pattern: string;
    regex: boolean;
    caseSensitive: boolean;
    kind: RuleKind;
    enabled: boolean;
    /** 규칙 하이라이트 색상 (#rrggbb). Rust는 판정에 사용하지 않고 프리셋 저장용으로만 보관한다 */
    color: string;
    /** 지정된 컬럼 값에만 규칙을 적용한다 (없으면 줄 전체). 컬럼 이름은 detectColumns 결과의 names */
    field?: string | null;
}

export interface FilterSpec {
    rules: FilterRule[];
    combine: FilterCombine;
    levels: LevelName[];
}

export interface FilterPreset {
    name: string;
    spec: FilterSpec;
}

/**
 * 필터 스펙의 정규식 유효성을 검사합니다.
 * spec에 필드 규칙이 있으면 id 파일의 감지된 컬럼으로 컬럼명도 검증합니다
 * (id가 null이면 컬럼 없음으로 간주해 필드 규칙은 무효 에러가 됩니다).
 */
export function validateFilter(
    id: number | null,
    spec: FilterSpec,
): Promise<void> {
    return invoke<void>("validate_filter", { id, spec });
}

/**
 * 백그라운드 필터 스캔을 시작하고 필터 ID를 반환합니다.
 * 같은 파일의 이전 필터는 자동 취소·제거됩니다.
 */
export function startFilter(
    id: number,
    spec: FilterSpec,
    onEvent: (event: SearchEvent) => void,
): Promise<number> {
    const channel = new Channel<SearchEvent>();
    channel.onmessage = onEvent;
    return invoke<number>("start_filter", { id, spec, onEvent: channel });
}

/**
 * 진행 중인 필터 스캔을 취소합니다.
 */
export function cancelFilter(filterId: number): Promise<void> {
    return invoke<void>("cancel_filter", { filterId });
}

/**
 * 저장된 필터 프리셋 목록을 조회합니다.
 */
export function listFilterPresets(): Promise<FilterPreset[]> {
    return invoke<FilterPreset[]>("list_filter_presets");
}

/**
 * 필터 프리셋을 저장합니다. 같은 이름이 있으면 덮어씁니다.
 */
export function saveFilterPreset(
    name: string,
    spec: FilterSpec,
): Promise<void> {
    return invoke<void>("save_filter_preset", { name, spec });
}

/**
 * 필터 프리셋을 삭제합니다.
 */
export function deleteFilterPreset(name: string): Promise<void> {
    return invoke<void>("delete_filter_preset", { name });
}

export interface Line {
    no: number;
    text: string;
    byteLen: number;
    truncated: boolean;
    highlights: [number, number][];
    /** 필터 규칙 하이라이트 [UTF-16 시작, UTF-16 끝, spec.rules 인덱스] */
    ruleHighlights: [number, number, number][];
    /** 컬럼 뷰용 분할 값. withFields=true이고 형식이 plain이 아닐 때만 채워진다 */
    fields?: string[];
    /** 병합 뷰에서 원본 순번 (병합 파일이 아니면 null) */
    source?: number | null;
    /** 병합 뷰에서 원본 줄 번호 (0-based, 병합 파일이 아니면 null) */
    sourceLine?: number | null;
}

export type SearchEvent =
    | {
          type: "progress";
          scannedBytes: number;
          totalBytes: number;
          matchCount: number;
      }
    | { type: "done"; total: number; capped: boolean }
    | { type: "cancelled" }
    | { type: "error"; message: string };

export interface SearchHit {
    index: number;
    line: number;
}

/**
 * 파일을 열고 백그라운드 인덱싱 진행률을 수신합니다.
 */
export function openFile(
    path: string,
    onProgress: (p: IndexProgress) => void,
): Promise<FileInfo> {
    const channel = new Channel<IndexProgress>();
    channel.onmessage = onProgress;
    return invoke<FileInfo>("open_file", { path, onProgress: channel });
}

/**
 * 검색어 문법 유효성을 검사합니다.
 */
export function validateQuery(query: QueryOptions): Promise<void> {
    return invoke<void>("validate_query", { query });
}

/**
 * 백그라운드 검색을 시작하고 검색 ID를 반환합니다.
 */
export function search(
    id: number,
    query: QueryOptions,
    filterId: number | null,
    onEvent: (event: SearchEvent) => void,
): Promise<number> {
    const channel = new Channel<SearchEvent>();
    channel.onmessage = onEvent;
    return invoke<number>("search", {
        id,
        query,
        filterId,
        onEvent: channel,
    });
}

/**
 * 진행 중인 검색을 취소합니다.
 */
export function cancelSearch(searchId: number): Promise<void> {
    return invoke<void>("cancel_search", { searchId });
}

/**
 * 현재 줄 번호 기준으로 다음 또는 이전 검색 결과를 탐색합니다.
 */
export function searchNav(
    searchId: number,
    fromLine: number,
    forward: boolean,
): Promise<SearchHit | null> {
    return invoke<SearchHit | null>("search_nav", {
        searchId,
        fromLine,
        forward,
    });
}

/**
 * 결과 목록 내 특정 인덱스의 검색 결과를 조회합니다.
 */
export function searchHitAt(
    searchId: number,
    index: number,
): Promise<SearchHit | null> {
    return invoke<SearchHit | null>("search_hit_at", { searchId, index });
}

/**
 * 스크롤바 미니맵용 검색 밀도(구간별 매치 줄 수)를 조회합니다.
 */
export function searchDensity(
    searchId: number,
    bins: number,
    totalLines: number,
): Promise<number[]> {
    return invoke<number[]>("search_density", {
        searchId,
        bins,
        totalLines,
    });
}

/**
 * 지정된 파일의 특정 범위 줄들을 가져옵니다.
 * withFields=true이고 파일 형식이 plain이 아니면 각 줄의 fields에 컬럼 분할 값이 채워집니다.
 */
export function getLines(
    id: number,
    start: number,
    count: number,
    query?: QueryOptions | null,
    spec?: FilterSpec | null,
    withFields?: boolean,
): Promise<Line[]> {
    return invoke<Line[]>("get_lines", {
        id,
        start,
        count,
        query: query ?? null,
        spec: spec ?? null,
        withFields: withFields ?? null,
    });
}

/**
 * 필터 모드: 검색 결과 목록의 특정 구간에 해당하는 줄들을 조회합니다.
 * withFields=true이고 파일 형식이 plain이 아니면 각 줄의 fields에 컬럼 분할 값이 채워집니다.
 */
export function getFilteredLines(
    id: number,
    searchId: number,
    startIndex: number,
    count: number,
    query?: QueryOptions | null,
    spec?: FilterSpec | null,
    withFields?: boolean,
): Promise<Line[]> {
    return invoke<Line[]>("get_filtered_lines", {
        id,
        searchId,
        startIndex,
        count,
        query: query ?? null,
        spec: spec ?? null,
        withFields: withFields ?? null,
    });
}

/**
 * 필터 결과 목록의 특정 구간에 해당하는 줄들을 조회합니다.
 * withFields=true이고 파일 형식이 plain이 아니면 각 줄의 fields에 컬럼 분할 값이 채워집니다.
 */
export function getFilterLines(
    id: number,
    filterId: number,
    startIndex: number,
    count: number,
    query?: QueryOptions | null,
    spec?: FilterSpec | null,
    withFields?: boolean,
): Promise<Line[]> {
    return invoke<Line[]>("get_filter_lines", {
        id,
        filterId,
        startIndex,
        count,
        query: query ?? null,
        spec: spec ?? null,
        withFields: withFields ?? null,
    });
}

/**
 * 필터 보기에서 실제 줄 번호가 처음 나타나는 필터 인덱스를 조회합니다.
 */
export function filterIndexOf(filterId: number, line: number): Promise<number> {
    return invoke<number>("filter_index_of", { filterId, line });
}

export type TailEvent =
    | {
          type: "appended";
          lineCount: number;
          totalBytes: number;
          oldLineCount: number;
          /** 활성 필터의 현재 줄 수 (필터가 없으면 null) */
          filterCount?: number | null;
      }
    | { type: "rotated"; reason: "truncated" | "replaced" }
    | { type: "error"; message: string };

/**
 * tail 모드(실시간 추적) 감시를 켜거나 끄고 이벤트를 수신합니다.
 */
export function setTail(
    id: number,
    enabled: boolean,
    onEvent: (event: TailEvent) => void,
): Promise<void> {
    const channel = new Channel<TailEvent>();
    channel.onmessage = onEvent;
    return invoke<void>("set_tail", { id, enabled, onEvent: channel });
}

/**
 * 열린 파일을 닫고 자원을 해제합니다.
 */
export function closeFile(id: number): Promise<void> {
    return invoke<void>("close_file", { id });
}

// ===== 컬럼 뷰 (CSV / JSON Lines, Phase 16) =====

/**
 * 파일의 컬럼 정보 (Rust ColumnsDto와 1:1, camelCase).
 * format이 "plain"이면 구조화된 형식이 아니므로 names는 빈 배열입니다.
 */
export interface Columns {
    /** 감지된 형식: "plain" | "csv" | "jsonl" */
    format: "plain" | "csv" | "jsonl";
    /** CSV 구분자 문자 (plain/jsonl이면 null) */
    delimiter: string | null;
    /** CSV 첫 줄이 헤더로 감지됐는지 여부 */
    hasHeader: boolean;
    /** 컬럼 이름 목록 (표시 순서) */
    names: string[];
}

/**
 * 파일의 컬럼 정보를 조회합니다 (형식 감지, 파일별 캐시).
 */
export function detectColumns(id: number): Promise<Columns> {
    return invoke<Columns>("detect_columns", { id });
}

export interface CopyResult {
    lines: number;
    bytes: number;
}

/**
 * 줄 범위 [start, end] (0-based, 양끝 포함)의 원문을 클립보드에 복사합니다.
 */
export function copyLines(
    id: number,
    start: number,
    end: number,
): Promise<CopyResult> {
    return invoke<CopyResult>("copy_lines", { id, start, end });
}

export interface FullLine {
    no: number;
    text: string;
    truncated: boolean;
    byteLen: number;
}

/**
 * 잘리지 않은 원문 전체 줄을 조회합니다. 너무 긴 줄은 잘려서 반환됩니다.
 */
export function getFullLine(id: number, no: number): Promise<FullLine | null> {
    return invoke<FullLine | null>("get_full_line", { id, no });
}

/**
 * 최근에 열었던 파일 경로 목록을 조회합니다.
 */
export function getRecentFiles(): Promise<string[]> {
    return invoke<string[]>("get_recent_files");
}

/**
 * Finder 파일 연결로 보관된 대기 경로 목록을 한 번만 가져옵니다 (콜드 스타트 대응).
 * 반환 후 백엔드에서 비워지므로 같은 경로가 두 번 열리지 않습니다.
 */
export async function takePendingOpen(): Promise<string[]> {
    const value = await invoke<string[] | string | null>("take_pending_open");
    // 구버전 백엔드(단일 경로 문자열)와의 호환을 위해 배열로 정규화한다
    if (value === null) return [];
    return Array.isArray(value) ? value : [value];
}

/**
 * 터미널 `riffle` 명령의 열기 요청 한 건 ("open-request" 이벤트 페이로드).
 * paths 가 있으면 그 경로들을(2개 이상이면 이어 보기), pattern 이 있으면
 * 앱이 패턴을 펼쳐 이어 보기로 연다 (Rust OpenRequestDto와 1:1).
 */
export interface OpenRequest {
    paths?: string[];
    pattern?: string;
}

/**
 * 콜드 스타트로 보관된 터미널 명령의 열기 요청 목록을 한 번만 가져옵니다.
 */
export function takePendingRequests(): Promise<OpenRequest[]> {
    return invoke<OpenRequest[]>("take_pending_requests");
}

/**
 * /usr/local/bin/riffle 래퍼를 설치합니다.
 * 반환값은 사용자에게 보여줄 안내 문구이고, 실패·취소 시 reject합니다.
 */
export function installCli(): Promise<string> {
    return invoke<string>("install_cli");
}

/**
 * 세션의 탭 하나: 경로 문자열(일반 파일) 또는 이어 보기 탭 정보.
 * 이어 보기 탭은 패턴으로 연 경우 pattern만 저장해 복원 시 다시 펼치고,
 * 직접 고른 탭은 멤버 경로 목록을 저장한다 (Rust SessionPathDto와 1:1).
 */
export type SessionTabEntry =
    string | { kind: "concat"; pattern?: string; paths?: string[] };

/**
 * 종료 시 저장된 탭 세션 (열린 탭 목록 + 활성 탭 인덱스).
 */
export interface Session {
    paths: SessionTabEntry[];
    activeIndex: number | null;
}

/**
 * 현재 탭 세션을 저장합니다.
 */
export function saveSession(session: Session): Promise<void> {
    return invoke<void>("save_session", { session });
}

/**
 * 저장된 탭 세션을 조회합니다. 복원 설정이 꺼져 있거나 세션이 없으면 null.
 */
export function loadSession(): Promise<Session | null> {
    return invoke<Session | null>("load_session");
}

/**
 * 네이티브 메뉴에서 발생한 이벤트 페이로드.
 * recent 항목은 id가 "open_recent"이고 path에 파일 경로가 담깁니다.
 */
export interface MenuEvent {
    id: string;
    path?: string;
}

/**
 * 앱 설정 (Rust Settings와 1:1).
 */
export interface Settings {
    autoCheckUpdates: boolean;
    /** 시작 시 이전 탭 세션 복원 여부 (기본 true) */
    restoreSession: boolean;
    /** 마지막으로 선택한 AWS 프로필 (없으면 기본 자격 증명 체인) */
    s3Profile: string | null;
    /** 서버 측 가속(에이전트)을 사용할 원격 호스트 목록 (기본 빈 목록) */
    agentHosts: string[];
}

/**
 * 현재 앱 설정을 조회합니다.
 */
export function getSettings(): Promise<Settings> {
    return invoke<Settings>("get_settings");
}

/**
 * 시작 시 업데이트 자동 확인 설정을 변경합니다.
 */
export function setAutoCheckUpdates(enabled: boolean): Promise<void> {
    return invoke<void>("set_auto_check_updates", { enabled });
}

// ===== 원격 파일 (SSH/SFTP, Phase 12) =====

/** ~/.ssh/config 의 Host 항목 */
export interface SshHost {
    alias: string;
    hostname: string | null;
    user: string | null;
}

/** 원격 디렉터리 목록의 한 항목 */
export interface RemoteEntry {
    name: string;
    isDir: boolean;
    size: number;
    /** 수정 시각 (unix 초), 없으면 null */
    mtime: number | null;
}

/**
 * ~/.ssh/config 의 Host 별칭 목록을 조회합니다.
 */
export function listSshHosts(): Promise<SshHost[]> {
    return invoke<SshHost[]>("list_ssh_hosts");
}

/** 목록 스트리밍 이벤트 (s3_list_stream / sftp_list_stream 공통 형태) */
export type ListEvent<E> =
    | { kind: "page"; entries: E[] }
    | { kind: "done"; total: number; truncated: boolean; cancelled: boolean }
    | { kind: "error"; message: string };

/**
 * 원격 호스트의 디렉터리 목록을 스트리밍으로 조회합니다.
 * namePrefix 가 있으면 해당 접두사로 시작하는 항목만 보냅니다.
 * onEvent 에 page/done/error 이벤트가 차례로 전달되고,
 * 반환값은 cancel_listing 으로 취소할 때 쓰는 목록 ID입니다.
 */
export function sftpListStream(
    host: string,
    path: string,
    namePrefix: string,
    onEvent: (e: ListEvent<RemoteEntry>) => void,
): Promise<number> {
    const channel = new Channel<ListEvent<RemoteEntry>>();
    channel.onmessage = onEvent;
    return invoke<number>("sftp_list_stream", {
        host,
        path,
        namePrefix,
        onEvent: channel,
    });
}

/**
 * 진행 중인 목록 스트림을 취소합니다. 이미 끝난 ID는 무시됩니다.
 */
export function cancelListing(listId: number): Promise<void> {
    return invoke<void>("cancel_listing", { listId });
}

/**
 * 원격 호스트의 홈 디렉터리 절대 경로를 조회합니다.
 */
export function remoteHome(host: string): Promise<string> {
    return invoke<string>("remote_home", { host });
}

// ===== S3 객체 열기 (Phase 13) =====

/** S3 접두사 목록의 한 항목 (폴더 또는 객체) */
export interface S3Entry {
    /** 접두사 기준 상대 이름 (폴더는 끝에 "/" 없음) */
    name: string;
    isDir: boolean;
    size: number;
    /** 수정 시각 (unix 초), 없으면 null */
    mtime: number | null;
}

/**
 * ~/.aws/config, ~/.aws/credentials 에 정의된 프로필 이름 목록을 조회합니다.
 * 키 값 등 다른 내용은 읽지 않습니다.
 */
export function listAwsProfiles(): Promise<string[]> {
    return invoke<string[]>("list_aws_profiles");
}

/**
 * 선택한 프로필(없으면 기본 체인) 또는 저장된 연결로 버킷 목록을 조회합니다.
 * connectionId가 있으면 연결 자격 증명을 사용하고 profile은 무시됩니다.
 * ListBuckets 권한이 없으면 에러를 반환합니다.
 */
export function s3ListBuckets(
    profile: string | null,
    connectionId: string | null,
): Promise<string[]> {
    return invoke<string[]>("s3_list_buckets", { profile, connectionId });
}

/**
 * 버킷의 접두사 아래 항목을 스트리밍으로 조회합니다.
 * namePrefix 가 있으면 서버 측에서 접두사 필터가 적용됩니다.
 * onEvent 에 page/done/error 이벤트가 차례로 전달되고,
 * 반환값은 cancel_listing 으로 취소할 때 쓰는 목록 ID입니다.
 */
export function s3ListStream(
    profile: string | null,
    connectionId: string | null,
    bucket: string,
    prefix: string,
    namePrefix: string,
    onEvent: (e: ListEvent<S3Entry>) => void,
): Promise<number> {
    const channel = new Channel<ListEvent<S3Entry>>();
    channel.onmessage = onEvent;
    return invoke<number>("s3_list_stream", {
        profile,
        connectionId,
        bucket,
        prefix,
        namePrefix,
        onEvent: channel,
    });
}

/**
 * S3 객체의 크기(바이트)를 조회합니다. uri는 "s3://bucket/key"
 * 또는 "s3://<연결id>@bucket/key" 형식입니다.
 */
export function s3Head(
    profile: string | null,
    connectionId: string | null,
    uri: string,
): Promise<number> {
    return invoke<number>("s3_head", { profile, connectionId, uri });
}

/**
 * S3 프로필 선택을 설정에 저장합니다. null이면 기본 자격 증명 체인을 사용합니다.
 */
export function setS3Profile(profile: string | null): Promise<void> {
    return invoke<void>("set_s3_profile", { profile });
}

/**
 * 버킷 즐겨찾기 목록을 조회합니다. 각 항목은 "bucket" 또는 "bucket/prefix/" 형식입니다.
 */
export function getS3Bookmarks(): Promise<string[]> {
    return invoke<string[]>("get_s3_bookmarks");
}

/**
 * 버킷 즐겨찾기 목록을 저장합니다.
 */
export function setS3Bookmarks(items: string[]): Promise<void> {
    return invoke<void>("set_s3_bookmarks", { items });
}

// ===== S3 저장된 연결 (Phase 19) =====

/**
 * 저장된 S3 액세스 키 연결 (비밀 키는 키체인에만 있고 여기엔 없다).
 * lastUsed는 unix 초, 사용 기록이 없으면 null.
 */
export interface S3Connection {
    id: string;
    name: string;
    accessKeyId: string;
    region: string | null;
    /** 시작 버킷 (선택) */
    bucket: string | null;
    /** 시작 경로/접두사 (선택) */
    prefix: string | null;
    lastUsed: number | null;
}

/** save_s3_connection 의 입력. 편집 시 secretKey가 null이면 기존 키 유지 */
export interface SaveS3ConnectionInput {
    /** null이면 새 연결 */
    id: string | null;
    name: string;
    accessKeyId: string;
    /** 새 연결은 필수, 편집 시 null이면 기존 키 유지 */
    secretKey: string | null;
    region: string | null;
    bucket: string | null;
    prefix: string | null;
}

/**
 * 저장된 S3 연결 목록을 조회합니다 (최근 사용순, 미사용은 뒤에 이름순).
 */
export function listS3Connections(): Promise<S3Connection[]> {
    return invoke<S3Connection[]>("list_s3_connections");
}

/**
 * S3 연결을 저장(생성·편집)합니다. 비밀 키는 macOS 키체인에 보관됩니다.
 */
export function saveS3Connection(
    input: SaveS3ConnectionInput,
): Promise<S3Connection> {
    return invoke<S3Connection>("save_s3_connection", { input });
}

/**
 * S3 연결을 삭제합니다. 키체인의 비밀 키도 함께 지워집니다.
 */
export function deleteS3Connection(id: string): Promise<void> {
    return invoke<void>("delete_s3_connection", { id });
}

// ===== 로그 시간순 병합 (Phase 17) =====

/** 병합 원본 정보 (Rust MergeSourceDto와 1:1, camelCase) */
export interface MergeSource {
    /** 원본 순번 (병합 대화상자의 선택 순서 = 동시각 우선순위) */
    index: number;
    /** 원본 파일 경로 또는 원격 URI */
    path: string;
    /** 병합 시점 스냅샷의 원본 줄 수 */
    lineCount: number;
}

/**
 * 열려 있는 파일 2~8개를 타임스탬프 기준으로 섞은 가상 병합 파일을 엽니다.
 * 반환된 FileInfo.path는 "merge://<id>"이고 source는 "merge"입니다.
 * localOffsetMinutes는 JS getTimezoneOffset()의 부호를 반전해 넘깁니다
 * (로컬 시각 = UTC + offset).
 */
export function openMerge(
    sourceIds: number[],
    onProgress: (p: IndexProgress) => void,
): Promise<FileInfo> {
    const channel = new Channel<IndexProgress>();
    channel.onmessage = onProgress;
    return invoke<FileInfo>("open_merge", {
        sourceIds,
        localOffsetMinutes: -new Date().getTimezoneOffset(),
        onProgress: channel,
    });
}

/**
 * 병합 뷰에서 유효 타임스탬프가 tsMs 이상인 첫 병합 위치를 조회합니다.
 * 없으면 병합 줄 수(끝 위치)를 반환합니다.
 */
export function mergePositionAtTime(id: number, tsMs: number): Promise<number> {
    return invoke<number>("merge_position_at_time", { id, tsMs });
}

/**
 * 병합 파일의 원본 목록(순번, 경로, 스냅샷 줄 수)을 조회합니다.
 */
export function mergeSources(id: number): Promise<MergeSource[]> {
    return invoke<MergeSource[]>("merge_sources", { id });
}

/**
 * 이어 보기 문서의 멤버들로 시간순 병합 문서를 만듭니다.
 * 멤버 LogFile을 재사용해 파일을 다시 열지 않으며, 멤버는 2~256개여야 합니다.
 * 반환된 FileInfo.path는 "merge://<id>"이고 source는 "merge"입니다.
 */
export function openMergeFromConcat(
    id: number,
    onProgress: (p: IndexProgress) => void,
): Promise<FileInfo> {
    const channel = new Channel<IndexProgress>();
    channel.onmessage = onProgress;
    return invoke<FileInfo>("open_merge_from_concat", {
        id,
        localOffsetMinutes: -new Date().getTimezoneOffset(),
        onProgress: channel,
    });
}

// ===== 여러 파일 이어 보기 (Phase 23) =====

/** 이어 보기 인덱싱 진행 이벤트 (Rust ConcatProgressDto와 1:1, camelCase) */
export interface ConcatProgress {
    processedBytes: number;
    totalBytes: number;
    lineCount: number;
    doneMembers: number;
    totalMembers: number;
    done: boolean;
    error: string | null;
    /** 완료 이벤트에만 실려 오는 멤버별 확정 줄 수 */
    memberLineCounts?: number[] | null;
}

/** 이어 보기 멤버 한 개의 정보 (Rust ConcatMemberInfo와 1:1, camelCase) */
export interface ConcatMemberInfo {
    /** 멤버 파일 경로 또는 원격 URI */
    path: string;
    /** 표시 이름 (마지막 경로 세그먼트) */
    displayName: string;
    /** 크기 (gz는 압축 크기) */
    size: number;
    /** 줄 수 — 인덱싱 완료 이벤트의 memberLineCounts로 갱신된다 */
    lineCount: number;
    /** 멤버의 시작 전체 줄 번호 — 앞 멤버가 모두 완료돼야 확정된다 */
    startLine: number | null;
}

/** open_concat 응답 (Rust ConcatInfo와 1:1, camelCase) */
export interface ConcatInfo {
    id: number;
    kind: string;
    /** 식별 경로 ("concat://<id>") */
    path: string;
    totalSize: number;
    members: ConcatMemberInfo[];
}

/**
 * 경로 목록을 순서대로 이어 붙인 가상 이어 보기 문서를 엽니다.
 * 이름순 정렬은 호출자가 정해 넘깁니다 (JS 기본 sort가 바이트 순과 같습니다).
 * 반환된 ConcatInfo.path는 "concat://<id>"입니다.
 */
export function openConcat(
    paths: string[],
    onProgress: (p: ConcatProgress) => void,
): Promise<ConcatInfo> {
    const channel = new Channel<ConcatProgress>();
    channel.onmessage = onProgress;
    return invoke<ConcatInfo>("open_concat", { paths, onProgress: channel });
}

/** 이어 보기 멤버의 표시 경로 목록을 조회합니다 (세션 복원·병합 전환용). */
export function concatMemberPaths(id: number): Promise<string[]> {
    return invoke<string[]>("concat_member_paths", { id });
}

/** 이어 보기 멤버 정보(경로, 표시 이름, 크기, 확정 줄 수)를 조회합니다. */
export function concatMembers(id: number): Promise<ConcatMemberInfo[]> {
    return invoke<ConcatMemberInfo[]>("concat_members", { id });
}

/** expand_glob_paths 응답 항목 (Rust GlobPathDto와 1:1) */
export interface GlobPath {
    path: string;
    size: number;
}

/**
 * 셸 스타일 패턴을 펼쳐 일치하는 로컬 파일 목록을 이름순으로 반환합니다.
 * 파일 이름 부분에만 *, ?, [abc], [a-z], [!x]를 쓸 수 있습니다.
 */
export function expandGlobPaths(pattern: string): Promise<GlobPath[]> {
    return invoke<GlobPath[]>("expand_glob_paths", { pattern });
}

// ===== 서버 측 가속 (원격 에이전트, Phase 18) =====

/**
 * 서버 측 가속(에이전트) 사용이 켜진 원격 호스트 목록을 조회합니다.
 * 켠 호스트의 sftp:// 파일을 열 때 원격 서버에서 인덱싱·검색·필터를 실행합니다.
 */
export function getAgentHosts(): Promise<string[]> {
    return invoke<string[]>("get_agent_hosts");
}

/**
 * 호스트별 서버 측 가속(에이전트) 사용을 켜거나 끄고 settings.json에 저장합니다.
 */
export function setAgentEnabled(host: string, enabled: boolean): Promise<void> {
    return invoke<void>("set_agent_enabled", { host, enabled });
}

// ===== 파일 개요 스캔 (Phase 22): 오류 분포 + 시간 히스토그램 =====

/** 개요 스캔 진행 이벤트 (Rust OverviewEvent와 1:1) */
export type OverviewEvent =
    | { kind: "progress"; fraction: number }
    | {
          kind: "done";
          /** 스캔 시점의 줄 수 */
          lineCount: number;
          /** 줄 번호를 lineCount 기준 최대 1000 구간으로 나눈 ERROR 줄 수 */
          posError: number[];
          /** 같은 구간의 WARN 줄 수 */
          posWarn: number[];
          /** 시간 분포(타임스탬프)를 인식했는지 여부 */
          hasTime: boolean;
          errorTotal: number;
          warnTotal: number;
      }
    | { kind: "cancelled" }
    | { kind: "error"; message: string };

/**
 * 파일 개요 스캔을 백그라운드에서 시작합니다.
 * 같은 파일의 이전 작업은 자동 취소·제거됩니다.
 * localOffsetMinutes는 JS getTimezoneOffset()의 부호를 반전해 넘깁니다 (병합과 동일).
 */
export function startOverview(
    id: number,
    onEvent: (event: OverviewEvent) => void,
): Promise<void> {
    const channel = new Channel<OverviewEvent>();
    channel.onmessage = onEvent;
    return invoke<void>("start_overview", {
        id,
        localOffsetMinutes: -new Date().getTimezoneOffset(),
        onEvent: channel,
    });
}

/**
 * 파일의 진행 중인 개요 스캔을 취소합니다. 이미 끝난 작업이면 무시됩니다.
 */
export function cancelOverview(id: number): Promise<void> {
    return invoke<void>("cancel_overview", { id });
}

/** get_timeline 응답의 막대 하나 (Rust TimeBucketDto와 1:1) */
export interface TimeBucket {
    startSec: number;
    total: number;
    error: number;
    warn: number;
    firstLine: number;
}

/** get_timeline 응답 (Rust TimelineDto와 1:1) */
export interface Timeline {
    /** 막대 하나가 덮는 초 수 */
    bucketSecs: number;
    /** 첫 막대의 시작 epoch 초 */
    startSec: number;
    /** 연속된 막대 목록 (빈 구간도 0으로 채움) */
    buckets: TimeBucket[];
}

/**
 * 완료된 개요의 시간 분포를 buckets 개 막대 히스토그램으로 조회합니다.
 * 개요가 없거나(미실행/진행 중) 타임스탬프를 인식하지 못한 파일이면 null.
 */
export function getTimeline(
    id: number,
    buckets: number,
): Promise<Timeline | null> {
    return invoke<Timeline | null>("get_timeline", { id, buckets });
}

// ===== 줄 북마크 (Phase 15) =====

/** 파일의 한 줄에 붙는 북마크 (Rust BookmarkDto와 1:1, camelCase) */
export interface Bookmark {
    /** 0-based 줄 번호 */
    line: number;
    /** 메모 */
    note: string;
    /** 표시 색상 ("#rrggbb") */
    color: string;
    /** 생성 시각 (unix 초) */
    createdAt: number;
}

/** 북마크 조회 결과 */
export interface Bookmarks {
    items: Bookmark[];
    /** 저장 이후 파일 내용이 바뀌어 북마크 위치가 어긋났을 수 있음 */
    stale: boolean;
}

/**
 * 열린 파일의 북마크 목록을 조회합니다.
 * 저장된 파일 지문과 현재 지문이 다르면 stale=true로 반환됩니다.
 */
export function getBookmarks(id: number): Promise<Bookmarks> {
    return invoke<Bookmarks>("get_bookmarks", { id });
}

/**
 * 열린 파일의 북마크 목록을 저장합니다.
 * 빈 목록이면 해당 파일의 북마크 항목을 삭제합니다.
 */
export function setBookmarks(id: number, items: Bookmark[]): Promise<void> {
    return invoke<void>("set_bookmarks", { id, items });
}
