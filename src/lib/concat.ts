// 여러 파일 이어 보기(Phase 23) 프론트엔드 헬퍼

/** 이어 보기 가상 파일 경로 접두사 (open_concat이 반환하는 ConcatInfo.path 형식) */
export const CONCAT_SCHEME = "concat://";

/** 경로가 이어 보기 가상 파일인지 확인합니다. */
export function isConcatPath(path: string): boolean {
    return path.startsWith(CONCAT_SCHEME);
}

/** 문자열 목록의 가장 긴 공통 접두사를 반환합니다. */
export function commonPrefix(names: string[]): string {
    if (names.length === 0) return "";
    let prefix = names[0];
    for (const name of names.slice(1)) {
        let i = 0;
        const max = Math.min(prefix.length, name.length);
        while (i < max && prefix[i] === name[i]) i++;
        prefix = prefix.slice(0, i);
        if (prefix === "") break;
    }
    return prefix;
}

/**
 * 이어 보기 탭 제목. 멤버 이름의 공통 접두사 + "*" + 개수입니다.
 * 공통 접두사가 4자 미만이면 "파일 N개"로 표시합니다.
 *   예) "pooq_ad_log.202611120000_* (10,688)" / "파일 3개"
 */
export function concatTabTitle(names: string[]): string {
    const count = names.length.toLocaleString("ko-KR");
    const prefix = commonPrefix(names);
    return prefix.length >= 4 ? `${prefix}* (${count})` : `파일 ${count}개`;
}

/**
 * 멤버 칩에 표시할 짧은 이름 — 공통 접두사를 뺀 나머지(길면 말줄임).
 * 접두사를 빼고 비면 원래 이름을 씁니다.
 */
export function concatMemberShortName(name: string, prefix: string): string {
    const rest =
        prefix.length > 0 && name.startsWith(prefix)
            ? name.slice(prefix.length).replace(/^\./, "")
            : name;
    const s = rest.length > 0 ? rest : name;
    return s.length > 12 ? `${s.slice(0, 11)}…` : s;
}

// ===== 최근 패턴 (localStorage, 최대 10개) =====

const RECENT_PATTERNS_KEY = "riffle.recentPatterns";

/** 최근에 사용한 열기 패턴 목록을 조회합니다 (최신순). */
export function loadRecentPatterns(): string[] {
    try {
        const raw = localStorage.getItem(RECENT_PATTERNS_KEY);
        if (raw === null) return [];
        const v: unknown = JSON.parse(raw);
        if (!Array.isArray(v)) return [];
        return v.filter((s): s is string => typeof s === "string");
    } catch {
        return [];
    }
}

/** 패턴을 최근 목록 맨 앞에 기록합니다 (중복 제거, 최대 10개). */
export function rememberPattern(pattern: string): void {
    try {
        const next = [
            pattern,
            ...loadRecentPatterns().filter((p) => p !== pattern),
        ];
        localStorage.setItem(
            RECENT_PATTERNS_KEY,
            JSON.stringify(next.slice(0, 10)),
        );
    } catch {
        // 저장 실패는 무시한다
    }
}
