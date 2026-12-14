import React, { useEffect, useMemo, useRef, useState } from "react";
import type { ConcatMemberInfo } from "@/lib/ipc";
import { mergeSourceColor } from "@/lib/merge";
import { concatMemberShortName } from "@/lib/concat";
import { formatBytes } from "@/lib/format";
import { s3DisplayPath } from "@/lib/remote";

/** 고정 행 높이(px) — 가상 스크롤 기준 */
const ROW_HEIGHT = 24;
/** 보이는 구간 위아래로 추가로 그리는 행 수 */
const OVERSCAN = 10;

interface ConcatMemberPanelProps {
    /** 멤버 목록 (열기 순서) */
    members: ConcatMemberInfo[];
    /** 멤버 이름 공통 접두사 (짧은 이름 표시용) */
    prefix: string;
    /** 현재 화면이 속한 멤버 번호 (강조용, 없으면 null) */
    currentMember: number | null;
    /** 멤버 클릭: 그 파일의 첫 줄로 이동 */
    onNavigate: (memberIndex: number) => void;
    /** [각각 탭으로 열기] — 멤버 경로 목록을 개별 탭으로 연다 */
    onOpenSeparately: () => void;
    /** [시간순 병합으로 보기] — 멤버들로 병합 문서를 만든다 */
    onMergeByTime: () => void;
    onClose: () => void;
}

/**
 * 이어 보기 멤버 목록 사이드 패널.
 * 멤버가 1만 개를 넘을 수 있으므로 가상 스크롤로 그린다.
 */
export const ConcatMemberPanel: React.FC<ConcatMemberPanelProps> = ({
    members,
    prefix,
    currentMember,
    onNavigate,
    onOpenSeparately,
    onMergeByTime,
    onClose,
}) => {
    const [filterText, setFilterText] = useState("");
    const scrollRef = useRef<HTMLDivElement | null>(null);
    const [scrollTop, setScrollTop] = useState(0);
    const [viewHeight, setViewHeight] = useState(0);

    // Esc로 닫기 (입력창에서는 입력이 우선 비워진다)
    useEffect(() => {
        const handleKeyDown = (e: KeyboardEvent) => {
            if (e.key !== "Escape") return;
            if (e.target instanceof HTMLInputElement && e.target.value !== "") {
                return;
            }
            e.preventDefault();
            e.stopPropagation();
            onClose();
        };
        window.addEventListener("keydown", handleKeyDown, true);
        return () => window.removeEventListener("keydown", handleKeyDown, true);
    }, [onClose]);

    // 뷰포트 크기 추적
    useEffect(() => {
        const el = scrollRef.current;
        if (el === null) return;
        const ro = new ResizeObserver(() => {
            setViewHeight(el.clientHeight);
        });
        ro.observe(el);
        setViewHeight(el.clientHeight);
        return () => ro.disconnect();
    }, []);

    // 현재 멤버가 바뀌면 그 행이 보이도록 스크롤한다 (최초 1회)
    const scrolledToCurrentRef = useRef(false);
    useEffect(() => {
        if (scrolledToCurrentRef.current || currentMember === null) return;
        const el = scrollRef.current;
        if (el === null) return;
        scrolledToCurrentRef.current = true;
        el.scrollTop = Math.max(0, (currentMember - 3) * ROW_HEIGHT);
    }, [currentMember]);

    /** 이름 필터가 적용된 멤버 목록 (원래 멤버 번호를 함께 보관) */
    const visible = useMemo(() => {
        const q = filterText.trim().toLowerCase();
        if (q === "") {
            return members.map((m, i) => ({ member: m, index: i }));
        }
        return members
            .map((m, i) => ({ member: m, index: i }))
            .filter((e) => e.member.displayName.toLowerCase().includes(q));
    }, [members, filterText]);

    const startIdx = Math.max(0, Math.floor(scrollTop / ROW_HEIGHT) - OVERSCAN);
    const endIdx = Math.min(
        visible.length,
        Math.ceil((scrollTop + viewHeight) / ROW_HEIGHT) + OVERSCAN,
    );
    const rows = visible.slice(startIdx, endIdx);

    return (
        <div className="w-80 shrink-0 flex flex-col border-l border-zinc-200 dark:border-zinc-800 bg-zinc-50/70 dark:bg-zinc-900/70">
            {/* 패널 헤더 */}
            <div className="h-9 shrink-0 px-3 flex items-center justify-between border-b border-zinc-200 dark:border-zinc-800">
                <span className="text-xs font-semibold text-zinc-700 dark:text-zinc-300">
                    파일 {members.length.toLocaleString("ko-KR")}개
                </span>
                <button
                    type="button"
                    onClick={onClose}
                    className="px-1.5 py-0.5 text-xs rounded text-zinc-500 dark:text-zinc-400 hover:bg-zinc-200 dark:hover:bg-zinc-700 cursor-pointer"
                    title="닫기 (Esc)"
                >
                    닫기
                </button>
            </div>

            {/* 이름 필터 */}
            <div className="px-3 py-2 shrink-0 border-b border-zinc-200 dark:border-zinc-800">
                <input
                    type="text"
                    value={filterText}
                    onChange={(e) => setFilterText(e.target.value)}
                    placeholder="파일 이름으로 찾기"
                    className="w-full h-7 px-2 text-xs font-mono bg-white dark:bg-zinc-950 border border-zinc-300 dark:border-zinc-700 rounded focus:outline-none focus:ring-1 focus:ring-blue-500 text-zinc-900 dark:text-zinc-100"
                    autoComplete="off"
                    spellCheck={false}
                />
            </div>

            {/* 멤버 목록 (가상 스크롤) */}
            <div
                ref={scrollRef}
                onScroll={(e) => setScrollTop(e.currentTarget.scrollTop)}
                className="flex-1 min-h-0 overflow-auto"
            >
                {visible.length === 0 ? (
                    <div className="px-3 py-6 text-center text-xs text-zinc-400 dark:text-zinc-500">
                        일치하는 파일이 없습니다
                    </div>
                ) : (
                    <div
                        style={{
                            height: visible.length * ROW_HEIGHT,
                            position: "relative",
                        }}
                    >
                        {rows.map(({ member, index }, i) => {
                            const isCurrent = index === currentMember;
                            const ready = member.startLine !== null;
                            return (
                                <button
                                    key={index}
                                    type="button"
                                    disabled={!ready}
                                    onClick={() => onNavigate(index)}
                                    title={s3DisplayPath(member.path, null)}
                                    className={`absolute left-0 right-0 flex items-center gap-1.5 px-2.5 text-left text-[11px] font-mono select-none ${
                                        isCurrent
                                            ? "bg-blue-100 dark:bg-blue-900/50 text-zinc-900 dark:text-zinc-100"
                                            : "text-zinc-700 dark:text-zinc-300 hover:bg-zinc-100 dark:hover:bg-zinc-800"
                                    } ${ready ? "cursor-pointer" : "opacity-50 cursor-default"}`}
                                    style={{
                                        top: (startIdx + i) * ROW_HEIGHT,
                                        height: ROW_HEIGHT,
                                    }}
                                >
                                    <span
                                        className="w-1.5 h-1.5 rounded-full shrink-0"
                                        style={{
                                            backgroundColor:
                                                mergeSourceColor(index),
                                        }}
                                    />
                                    <span className="flex-1 truncate">
                                        {concatMemberShortName(
                                            member.displayName,
                                            prefix,
                                        )}
                                    </span>
                                    <span className="text-zinc-400 dark:text-zinc-500 shrink-0">
                                        {member.lineCount > 0
                                            ? `${member.lineCount.toLocaleString("ko-KR")}줄`
                                            : "…"}
                                    </span>
                                    <span className="text-zinc-400 dark:text-zinc-500 shrink-0 w-14 text-right">
                                        {formatBytes(member.size)}
                                    </span>
                                </button>
                            );
                        })}
                    </div>
                )}
            </div>

            {/* 패널 푸터: 멤버를 다른 방식으로 여는 버튼들 */}
            <div className="shrink-0 flex items-center justify-end gap-2 px-3 py-2 border-t border-zinc-200 dark:border-zinc-800">
                <button
                    type="button"
                    onClick={onOpenSeparately}
                    disabled={members.length > 50}
                    title={
                        members.length > 50
                            ? "멤버가 50개를 넘어 각각 열 수 없습니다"
                            : "멤버 파일을 각각 탭으로 엽니다"
                    }
                    className="px-2.5 py-1 text-[11px] font-medium rounded-md bg-zinc-100 text-zinc-700 hover:bg-zinc-200 dark:bg-zinc-800 dark:text-zinc-300 dark:hover:bg-zinc-700 disabled:opacity-40 cursor-pointer"
                >
                    각각 탭으로 열기
                </button>
                <button
                    type="button"
                    onClick={onMergeByTime}
                    disabled={members.length > 256}
                    title={
                        members.length > 256
                            ? "멤버가 256개를 넘어 병합할 수 없습니다"
                            : "멤버들을 타임스탬프 순으로 섞은 병합 뷰를 새 탭으로 엽니다"
                    }
                    className="px-2.5 py-1 text-[11px] font-medium rounded-md bg-violet-100 text-violet-700 hover:bg-violet-200 dark:bg-violet-900/60 dark:text-violet-300 dark:hover:bg-violet-900 disabled:opacity-40 cursor-pointer"
                >
                    시간순 병합으로 보기
                </button>
            </div>
        </div>
    );
};

ConcatMemberPanel.displayName = "ConcatMemberPanel";
