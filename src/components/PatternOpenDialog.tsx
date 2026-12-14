import React, { useCallback, useEffect, useRef, useState } from "react";
import { expandGlobPaths, type GlobPath } from "@/lib/ipc";
import {
    concatTabTitle,
    loadRecentPatterns,
    rememberPattern,
} from "@/lib/concat";
import { formatBytes } from "@/lib/format";
import { MAX_MERGE_SOURCES } from "@/components/MergeDialog";

/** 패턴 입력 → expand_glob_paths 호출 디바운스(ms) */
const EXPAND_DEBOUNCE_MS = 300;
/** 미리보기 목록에 표시할 최대 개수 (그 뒤는 "외 N개"로 요약) */
const PREVIEW_LIMIT = 500;
/** "각각 탭"으로 열 수 있는 최대 파일 수 */
const MAX_TABS = 50;

interface PatternOpenDialogProps {
    onClose: () => void;
    /** [이어 보기]: 일치 파일을 하나의 이어 보기 탭으로 연다 (pattern은 세션 저장용) */
    onConcat: (paths: string[], pattern: string) => void;
    /** [시간순 병합]: 일치 파일을 직접 경로로 이어 본 뒤 병합은 App이 만든다 */
    onMerge: (paths: string[]) => void;
    /** [각각 탭]: 일치 파일을 개별 탭으로 연다 */
    onSeparate: (paths: string[]) => void;
}

/**
 * 패턴으로 열기 대화상자 (⌘⌥O).
 * 셸 스타일 패턴(`~/Downloads/test_log_202612*`)을 디바운스로 펼쳐
 * 개수·총 크기와 목록 미리보기를 보여 주고, 이어 보기/병합/개별 탭을 고른다.
 */
export const PatternOpenDialog: React.FC<PatternOpenDialogProps> = ({
    onClose,
    onConcat,
    onMerge,
    onSeparate,
}) => {
    const [pattern, setPattern] = useState("");
    const [matches, setMatches] = useState<GlobPath[] | null>(null);
    const [expandError, setExpandError] = useState<string | null>(null);
    const [expanding, setExpanding] = useState(false);
    const [recentPatterns, setRecentPatterns] =
        useState<string[]>(loadRecentPatterns);
    // 최신 확장 요청만 반영하기 위한 세대 번호
    const seqRef = useRef(0);
    const debounceRef = useRef<number | null>(null);

    const runExpand = useCallback((p: string) => {
        const seq = ++seqRef.current;
        const trimmed = p.trim();
        if (trimmed === "") {
            setMatches(null);
            setExpandError(null);
            setExpanding(false);
            return;
        }
        setExpanding(true);
        expandGlobPaths(trimmed)
            .then((list) => {
                if (seq !== seqRef.current) return;
                setMatches(list);
                setExpandError(null);
                setExpanding(false);
            })
            .catch((err: unknown) => {
                if (seq !== seqRef.current) return;
                setMatches(null);
                setExpandError(
                    typeof err === "string"
                        ? err
                        : err instanceof Error
                          ? err.message
                          : "패턴을 펼치지 못했습니다.",
                );
                setExpanding(false);
            });
    }, []);

    const handleChange = (value: string) => {
        setPattern(value);
        if (debounceRef.current !== null) {
            clearTimeout(debounceRef.current);
        }
        debounceRef.current = window.setTimeout(() => {
            debounceRef.current = null;
            runExpand(value);
        }, EXPAND_DEBOUNCE_MS);
    };

    // 언마운트 시 디바운스 타이머 정리
    useEffect(
        () => () => {
            if (debounceRef.current !== null) {
                clearTimeout(debounceRef.current);
            }
        },
        [],
    );

    // Esc로 닫기 (입력창에선 입력 비우기 → 그래도 비어 있으면 닫기)
    useEffect(() => {
        const handleKeyDown = (e: KeyboardEvent) => {
            if (e.key === "Escape") {
                e.preventDefault();
                e.stopPropagation();
                onClose();
            }
        };
        window.addEventListener("keydown", handleKeyDown);
        return () => window.removeEventListener("keydown", handleKeyDown);
    }, [onClose]);

    const count = matches?.length ?? 0;
    const totalBytes = (matches ?? []).reduce((acc, m) => acc + m.size, 0);
    const paths = (matches ?? []).map((m) => m.path);
    const canConcat = count > 0;
    const canMerge = count >= 2 && count <= MAX_MERGE_SOURCES;
    const canSeparate = count > 0 && count <= MAX_TABS;

    const confirm = useCallback(
        (action: "concat" | "merge" | "separate") => {
            if (matches === null || matches.length === 0) return;
            rememberPattern(pattern.trim());
            setRecentPatterns(loadRecentPatterns());
            if (action === "concat") onConcat(paths, pattern.trim());
            else if (action === "merge") onMerge(paths);
            else onSeparate(paths);
        },
        [matches, paths, pattern, onConcat, onMerge, onSeparate],
    );

    const preview = (matches ?? []).slice(0, PREVIEW_LIMIT);
    const previewNames = (matches ?? []).map(
        (m) => m.path.split("/").pop() ?? m.path,
    );

    return (
        <div
            role="dialog"
            aria-modal="true"
            aria-label="패턴으로 열기"
            className="fixed inset-0 z-50 flex items-start justify-center pt-[10vh] bg-black/30 dark:bg-black/50"
            onMouseDown={(e) => {
                if (e.target === e.currentTarget) onClose();
            }}
        >
            <div className="w-[34rem] max-h-[75vh] flex flex-col rounded-lg border border-zinc-300 dark:border-zinc-700 bg-white dark:bg-zinc-900 shadow-xl p-4">
                <div className="flex items-center justify-between mb-1">
                    <div className="text-sm font-semibold text-zinc-800 dark:text-zinc-200">
                        패턴으로 열기
                    </div>
                    <button
                        type="button"
                        onClick={onClose}
                        className="px-2 py-0.5 text-xs rounded text-zinc-500 dark:text-zinc-400 hover:bg-zinc-200 dark:hover:bg-zinc-700 cursor-pointer"
                        title="닫기 (Esc)"
                    >
                        닫기
                    </button>
                </div>
                <p className="text-[11px] text-zinc-500 dark:text-zinc-400 mb-2">
                    파일 이름에 * ? [abc] [a-z] [!x]를 쓸 수 있습니다. 예:
                    ~/Downloads/test_log_202612*
                </p>

                {/* 패턴 입력 */}
                <input
                    type="text"
                    value={pattern}
                    onChange={(e) => handleChange(e.target.value)}
                    onKeyDown={(e) => {
                        if (e.key === "Enter" && canConcat) {
                            e.preventDefault();
                            confirm("concat");
                        }
                    }}
                    placeholder="~/Downloads/test_log_202612*"
                    autoFocus
                    className="w-full h-9 px-2.5 text-sm font-mono bg-white dark:bg-zinc-950 border border-zinc-300 dark:border-zinc-700 rounded focus:outline-none focus:ring-1 focus:ring-blue-500 text-zinc-900 dark:text-zinc-100"
                    autoComplete="off"
                    spellCheck={false}
                />

                {/* 최근 패턴 드롭다운 */}
                {recentPatterns.length > 0 && (
                    <div className="mt-1.5 flex items-center gap-2">
                        <span className="text-[10px] text-zinc-400 dark:text-zinc-500 shrink-0">
                            최근
                        </span>
                        <select
                            value=""
                            onChange={(e) => {
                                if (e.target.value !== "") {
                                    handleChange(e.target.value);
                                }
                            }}
                            className="h-6 text-[11px] font-mono bg-white dark:bg-zinc-950 border border-zinc-300 dark:border-zinc-700 rounded text-zinc-700 dark:text-zinc-300 cursor-pointer max-w-full"
                        >
                            <option value="">선택…</option>
                            {recentPatterns.map((p) => (
                                <option key={p} value={p} title={p}>
                                    {p}
                                </option>
                            ))}
                        </select>
                    </div>
                )}

                {/* 확장 결과 요약 + 에러 */}
                <div className="mt-2 min-h-5 text-[11px]">
                    {expandError !== null ? (
                        <span className="text-rose-600 dark:text-rose-400 whitespace-pre-wrap break-all">
                            {expandError}
                        </span>
                    ) : expanding ? (
                        <span className="text-zinc-400 dark:text-zinc-500">
                            파일 찾는 중…
                        </span>
                    ) : matches !== null ? (
                        count === 0 ? (
                            <span className="text-zinc-500 dark:text-zinc-400">
                                일치하는 파일이 없습니다
                            </span>
                        ) : (
                            <span className="text-zinc-600 dark:text-zinc-400">
                                {count.toLocaleString("ko-KR")}개 파일 · 총{" "}
                                {formatBytes(totalBytes)}
                                {count >= 2 && (
                                    <span className="ml-1 text-zinc-400 dark:text-zinc-500">
                                        ({concatTabTitle(previewNames)})
                                    </span>
                                )}
                            </span>
                        )
                    ) : null}
                </div>

                {/* 목록 미리보기 */}
                {preview.length > 0 && (
                    <div className="mt-1.5 flex-1 min-h-0 overflow-y-auto border border-zinc-200 dark:border-zinc-700 rounded-md font-mono text-[11px]">
                        {preview.map((m) => (
                            <div
                                key={m.path}
                                className="flex items-center gap-2 px-2.5 py-1 border-b border-zinc-100 dark:border-zinc-800 last:border-b-0"
                                title={m.path}
                            >
                                <span className="flex-1 truncate text-zinc-700 dark:text-zinc-300">
                                    {m.path}
                                </span>
                                <span className="text-zinc-400 dark:text-zinc-500 shrink-0">
                                    {formatBytes(m.size)}
                                </span>
                            </div>
                        ))}
                        {count > PREVIEW_LIMIT && (
                            <div className="px-2.5 py-1.5 text-zinc-400 dark:text-zinc-500">
                                … 외{" "}
                                {(count - PREVIEW_LIMIT).toLocaleString(
                                    "ko-KR",
                                )}
                                개
                            </div>
                        )}
                    </div>
                )}

                {/* 액션 버튼 */}
                <div className="flex items-center justify-end gap-2 mt-3">
                    <button
                        type="button"
                        onClick={() => confirm("separate")}
                        disabled={!canSeparate}
                        title={
                            canSeparate
                                ? "일치하는 파일을 각각 탭으로 엽니다"
                                : count > MAX_TABS
                                  ? `${MAX_TABS}개를 넘어 각각 열 수 없습니다`
                                  : "일치하는 파일이 없습니다"
                        }
                        className="px-3 py-1.5 text-xs font-medium rounded-md bg-zinc-100 text-zinc-700 hover:bg-zinc-200 dark:bg-zinc-800 dark:text-zinc-300 dark:hover:bg-zinc-700 disabled:opacity-40 cursor-pointer"
                    >
                        각각 탭
                    </button>
                    <button
                        type="button"
                        onClick={() => confirm("merge")}
                        disabled={!canMerge}
                        title={
                            canMerge
                                ? "일치하는 파일을 타임스탬프 순으로 섞은 병합 뷰를 엽니다"
                                : count > MAX_MERGE_SOURCES
                                  ? `${MAX_MERGE_SOURCES}개를 넘어 병합할 수 없습니다`
                                  : "일치하는 파일이 2개 이상이어야 합니다"
                        }
                        className="px-3 py-1.5 text-xs font-medium rounded-md bg-violet-100 text-violet-700 hover:bg-violet-200 dark:bg-violet-900/60 dark:text-violet-300 dark:hover:bg-violet-900 disabled:opacity-40 cursor-pointer"
                    >
                        시간순 병합
                    </button>
                    <button
                        type="button"
                        onClick={() => confirm("concat")}
                        disabled={!canConcat}
                        title={
                            canConcat
                                ? "일치하는 파일을 이름순으로 이어 붙인 뷰를 엽니다 (Enter)"
                                : "일치하는 파일이 없습니다"
                        }
                        className="px-3 py-1.5 text-xs font-medium rounded-md bg-blue-600 text-white hover:bg-blue-500 disabled:opacity-40 cursor-pointer shadow-xs"
                    >
                        이어 보기
                    </button>
                </div>
            </div>
        </div>
    );
};

PatternOpenDialog.displayName = "PatternOpenDialog";
