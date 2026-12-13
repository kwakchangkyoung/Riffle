//! 여러 로그 파일을 순서대로 이어 붙인 가상 문서 (이어 보기).
//!
//! 병합 뷰(MergeIndex)와 대칭이지만 시간순 재배열 대신 멤버 순서를 그대로
//! 누적한다. 전체 줄 번호 = 앞쪽 멤버들의 줄 수 합 + 멤버 내 줄 번호이며,
//! 한 멤버가 개행 없이 끝나도 다음 멤버의 첫 줄은 별도 줄로 유지된다.
//!
//! 멤버가 수만 개가 될 수 있으므로 fd를 멤버마다 잡아 두지 않는다
//! (로컬 멤버는 LogFile::open_lazy, gz 멤버는 open_gzip_lazy의 지연 소스).
//! 인덱싱은 내부 작업자 풀(최소 4개~코어 수)이 멤버 단위로 병렬 처리하고,
//! 동시에 여는 fd는 작업자 수에만 비례한다.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use crate::error::{Error, Result};
use crate::gz::{GzMemberSource, GzWriter};
use crate::lines::LogFile;
use crate::overview::{Overview, POS_BINS, SecBucket};

/// 이어 보기 멤버 수 상한 (방어용)
pub const MAX_CONCAT_MEMBERS: usize = 100_000;

/// 이어 보기 멤버 한 개의 입력 묶음.
/// 이름순 정렬 등 멤버 순서는 호출자가 정해 넘긴다.
pub struct ConcatMember {
    /// 멤버 파일 (로컬은 지연 소스로 열어 fd를 잡지 않는다)
    pub file: Arc<LogFile>,
    /// gzip 멤버의 해제 소스 (build()가 멤버를 처리할 때 한 번 소비해
    /// 그때 GzWriter를 만든다 — 소스 fd를 미리 잡지 않기 위해)
    pub gz_source: Option<GzMemberSource>,
    /// 해제 임시 파일 경로 (문서 drop 시 삭제)
    pub temp_path: Option<PathBuf>,
    /// 진행률 분모 바이트 (일반: 내용 크기, gzip: 압축 크기)
    pub weight: u64,
}

/// 이어 보기 한 줄의 위치 (멤버 번호 + 멤버 내 줄 번호)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConcatLine {
    /// 멤버 순번 (열기 순서)
    pub member: u32,
    /// 멤버 내 줄 번호 (0-based)
    pub line: u64,
}

/// 이어 보기 인덱싱 진행 상태
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ConcatProgress {
    /// 처리 바이트 합 (멤버별 인덱싱 바이트 또는 gz 압축 읽기 바이트)
    pub processed_bytes: u64,
    /// 전체 바이트 합 (멤버 weight 합)
    pub total_bytes: u64,
    /// 현재까지 확인된 전체 줄 수 (앞쪽 연속 완료 구간 + 진행 중인 첫 멤버 부분)
    pub line_count: u64,
    /// 처리를 끝낸 멤버 수 (부분 완료·오류 포함)
    pub done_members: usize,
    /// 전체 멤버 수
    pub total_members: usize,
    /// 모든 멤버 처리 완료 여부
    pub done: bool,
}

// 멤버 상태
const PENDING: u8 = 0;
const INDEXING: u8 = 1;
const DONE: u8 = 2;

/// 이어 보기 가상 문서.
/// 멤버별 줄 수의 누적 합으로 전체 줄 번호 ↔ (멤버, 멤버 내 줄 번호)를 변환한다.
/// 인덱싱 중에도 앞에서부터 연속 완료된 구간은 즉시 줄 수에 반영되고
/// 읽을 수 있다 (앞 파일을 먼저 볼 수 있게).
pub struct ConcatDoc {
    members: Vec<Arc<LogFile>>,
    /// gz 멤버의 해제 소스 (멤버별 1회 소비)
    gz_sources: Mutex<Vec<Option<GzMemberSource>>>,
    /// 멤버별 해제 임시 파일 경로 (gz 멤버만 Some, drop 시 삭제)
    temp_paths: Vec<Option<PathBuf>>,
    /// 멤버별 상태 (PENDING/INDEXING/DONE)
    states: Vec<AtomicU8>,
    /// 멤버별 완료 시점 줄 수 (states==DONE 이후 유효)
    final_lines: Vec<AtomicU64>,
    /// 멤버별 처리 바이트 (인덱싱 바이트 또는 압축 읽기 바이트)
    processed: Vec<AtomicU64>,
    /// 전체 진행률 분모 (멤버 weight 합)
    total_bytes: u64,
    /// 멤버별 처리 바이트 합 (진행률 분자)
    processed_total: AtomicU64,
    /// 다음 인덱싱할 멤버 번호 (작업자가 fetch_add로 획득)
    next: AtomicUsize,
    /// 앞에서부터 연속 완료된 멤버 수
    prefix_done: AtomicUsize,
    /// prefix_cum[i] = 멤버 i의 시작 전체 줄 번호 (i <= prefix_done에서만 유효)
    prefix_cum: Vec<AtomicU64>,
    /// prefix 전진 직렬화
    prefix_lock: Mutex<()>,
    /// 처리 완료 멤버 수
    done_members: AtomicUsize,
    /// 멤버별 오류 메시지 (첫 오류만 기록, 부분 결과는 유효)
    errors: Vec<Mutex<Option<String>>>,
    /// 전체 처리 종료 여부 (취소로 중간에 멈춰도 true)
    done: AtomicBool,
}

impl ConcatDoc {
    /// 멤버 목록으로 이어 보기 문서를 만든다. 인덱싱은 build()에서 수행한다.
    pub fn new(members: Vec<ConcatMember>) -> ConcatDoc {
        let n = members.len();
        let files: Vec<Arc<LogFile>> = members.iter().map(|m| m.file.clone()).collect();
        let total_bytes: u64 = members.iter().map(|m| m.weight).sum();
        let temp_paths: Vec<Option<PathBuf>> =
            members.iter().map(|m| m.temp_path.clone()).collect();
        let gz_sources: Vec<Option<GzMemberSource>> =
            members.into_iter().map(|m| m.gz_source).collect();
        ConcatDoc {
            members: files,
            gz_sources: Mutex::new(gz_sources),
            temp_paths,
            states: (0..n).map(|_| AtomicU8::new(PENDING)).collect(),
            final_lines: (0..n).map(|_| AtomicU64::new(0)).collect(),
            processed: (0..n).map(|_| AtomicU64::new(0)).collect(),
            total_bytes,
            processed_total: AtomicU64::new(0),
            next: AtomicUsize::new(0),
            prefix_done: AtomicUsize::new(0),
            prefix_cum: (0..=n).map(|_| AtomicU64::new(0)).collect(),
            prefix_lock: Mutex::new(()),
            done_members: AtomicUsize::new(0),
            errors: (0..n).map(|_| Mutex::new(None)).collect(),
            done: AtomicBool::new(false),
        }
    }

    /// 멤버 파일 목록을 반환한다.
    pub fn members(&self) -> &[Arc<LogFile>] {
        &self.members
    }

    /// 멤버 수를 반환한다.
    pub fn member_count(&self) -> usize {
        self.members.len()
    }

    /// 전체 인덱싱을 수행한다 (블로킹 — 호출자가 별도 스레드에서 실행).
    /// 내부 작업자 풀(max(4, 코어 수))이 멤버를 번호 순으로 하나씩 가져와
    /// 인덱싱하므로 큰 멤버 하나가 전체를 독점하지 않는다.
    /// cancel이 서면 더 이상 새 멤버를 시작하지 않고 Ok(())로 중단한다.
    /// 멤버 개별 오류는 부분 결과를 남기고 errors에 기록한다.
    pub fn build(
        &self,
        cancel: &AtomicBool,
        on_progress: &mut (dyn FnMut(ConcatProgress) + Send),
    ) -> Result<()> {
        let n = self.members.len();
        // 진행 콜백은 모든 작업자 스레드가 공유하므로 뮤텍스로 직렬화한다
        let cb = Mutex::new(&mut *on_progress);
        let send = |p: ConcatProgress| {
            let mut cb = cb.lock().unwrap_or_else(|p| p.into_inner());
            cb(p);
        };
        send(self.progress());
        if n == 0 {
            self.done.store(true, Ordering::Release);
            return Ok(());
        }
        let workers = rayon::current_num_threads().max(4).min(n);
        std::thread::scope(|s| {
            for _ in 0..workers {
                s.spawn(|| {
                    loop {
                        if cancel.load(Ordering::Relaxed) {
                            return;
                        }
                        let i = self.next.fetch_add(1, Ordering::Relaxed);
                        if i >= n {
                            return;
                        }
                        self.run_member(i, cancel, &send);
                    }
                });
            }
        });
        self.done.store(true, Ordering::Release);
        send(self.progress());
        Ok(())
    }

    /// 멤버 i를 인덱싱(gz이면 해제)하고 완료로 표시한다.
    /// 오류는 기록하되 부분 결과는 유효하게 둔다.
    fn run_member(&self, i: usize, cancel: &AtomicBool, send: &(dyn Fn(ConcatProgress) + Sync)) {
        self.states[i].store(INDEXING, Ordering::Release);
        let file = &self.members[i];
        let result = {
            let source = self.gz_sources.lock().unwrap_or_else(|p| p.into_inner())[i].take();
            if let Some(source) = source {
                // 소스 fd와 임시 쓰기 fd는 이 멤버를 처리하는 동안만 연다
                let temp_path = self.temp_paths[i]
                    .clone()
                    .expect("gz 멤버는 temp_path가 있어야 합니다");
                GzWriter::open_lazy(source, &temp_path).and_then(|w| {
                    w.run(file, cancel, &mut |p| {
                        self.bump_processed(i, p.compressed_read);
                        send(self.progress());
                    })
                })
            } else if file.index().progress().done {
                Ok(())
            } else {
                file.build_index(cancel, &mut |p| {
                    self.bump_processed(i, p.indexed_bytes);
                    send(self.progress());
                })
            }
        };
        if let Err(e) = result {
            *self.errors[i].lock().unwrap_or_else(|p| p.into_inner()) = Some(e.to_string());
        }
        self.final_lines[i].store(file.index().line_count(), Ordering::Release);
        self.states[i].store(DONE, Ordering::Release);
        self.advance_prefix();
        self.done_members.fetch_add(1, Ordering::Relaxed);
        send(self.progress());
    }

    /// 앞에서부터 연속 완료된 구간(prefix)을 DONE 상태인 만큼 전진한다.
    /// 누적 시작 줄 번호(prefix_cum)를 함께 채운다.
    fn advance_prefix(&self) {
        let _guard = self.prefix_lock.lock().unwrap_or_else(|p| p.into_inner());
        let n = self.members.len();
        let mut p = self.prefix_done.load(Ordering::Acquire);
        while p < n && self.states[p].load(Ordering::Acquire) == DONE {
            let next = self.prefix_cum[p].load(Ordering::Acquire)
                + self.final_lines[p].load(Ordering::Acquire);
            self.prefix_cum[p + 1].store(next, Ordering::Release);
            p += 1;
        }
        self.prefix_done.store(p, Ordering::Release);
    }

    /// 멤버 i의 진행 바이트를 갱신하고 전체 합에 차분만 더한다.
    fn bump_processed(&self, i: usize, v: u64) {
        let old = self.processed[i].swap(v, Ordering::Relaxed);
        self.processed_total
            .fetch_add(v.saturating_sub(old), Ordering::Relaxed);
    }

    /// 현재 진행 상태를 반환한다.
    pub fn progress(&self) -> ConcatProgress {
        ConcatProgress {
            processed_bytes: self
                .processed_total
                .load(Ordering::Relaxed)
                .min(self.total_bytes),
            total_bytes: self.total_bytes,
            line_count: self.line_count(),
            done_members: self.done_members.load(Ordering::Relaxed),
            total_members: self.members.len(),
            done: self.done.load(Ordering::Acquire),
        }
    }

    /// 확인된 전체 줄 수를 반환한다.
    /// 앞에서부터 연속 완료된 멤버들의 줄 합에, 바로 뒤 멤버의 확인된
    /// 줄 수(진행 중이면 현재까지 인덱싱된 부분, 미시작이면 0)를 더한 값으로
    /// 단조 증가한다. 완료 직후 누적 합 전진 전에도 그 멤버의 줄 수가
    /// 빠지지 않도록 완료 상태의 최종 줄 수를 더한다.
    pub fn line_count(&self) -> u64 {
        let p = self.prefix_done.load(Ordering::Acquire);
        let mut total = self.prefix_cum[p].load(Ordering::Acquire);
        if p < self.members.len() {
            total += self.member_line_count(p);
        }
        total
    }

    /// 전체 처리 완료 여부를 반환한다.
    pub fn is_done(&self) -> bool {
        self.done.load(Ordering::Acquire)
    }

    /// 멤버의 시작 전체 줄 번호를 반환한다.
    /// 앞쪽 멤버들이 모두 완료돼 누적 합이 확정된 경우에만 Some.
    pub fn member_start(&self, member: usize) -> Option<u64> {
        if member <= self.prefix_done.load(Ordering::Acquire) && member <= self.members.len() {
            Some(self.prefix_cum[member].load(Ordering::Acquire))
        } else {
            None
        }
    }

    /// 멤버의 확인된 줄 수를 반환한다 (진행 중이면 현재까지 인덱싱된 부분).
    pub fn member_line_count(&self, member: usize) -> u64 {
        if member >= self.members.len() {
            return 0;
        }
        if self.states[member].load(Ordering::Acquire) == DONE {
            self.final_lines[member].load(Ordering::Acquire)
        } else {
            self.members[member].index().line_count()
        }
    }

    /// 멤버가 차지하는 전체 줄 범위를 반환한다.
    /// 시작을 알 수 없는 멤버는 None. 진행 중인 멤버는 현재까지의 부분 범위다.
    pub fn member_range(&self, member: usize) -> Option<Range<u64>> {
        if member >= self.members.len() {
            return None;
        }
        let start = self.member_start(member)?;
        Some(start..start + self.member_line_count(member))
    }

    /// 전체 줄 번호를 (멤버 번호, 멤버 내 줄 번호)로 변환한다.
    /// 확인 범위 밖이면 None.
    pub fn locate(&self, global_line: u64) -> Option<(u32, u64)> {
        if global_line >= self.line_count() {
            return None;
        }
        let p = self.prefix_done.load(Ordering::Acquire);
        // prefix_cum[i] <= global_line 인 가장 큰 i (i in 0..=p, cum[0]=0이라 i>=0 보장)
        let mut lo = 0usize;
        let mut hi = p + 1;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.prefix_cum[mid].load(Ordering::Acquire) <= global_line {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let i = lo - 1;
        let local = global_line - self.prefix_cum[i].load(Ordering::Acquire);
        if i < p {
            // 완료된 멤버: local < final_lines[i]가 prefix 불변조건으로 보장된다
            Some((i as u32, local))
        } else if i < self.members.len() && local < self.members[i].index().line_count() {
            // 진행 중인 첫 멤버의 이미 인덱싱된 부분
            Some((i as u32, local))
        } else {
            None
        }
    }

    /// (멤버 번호, 멤버 내 줄 번호)를 전체 줄 번호로 변환한다 (locate의 역).
    /// 시작 위치가 확정되지 않았거나 멤버 내 범위를 벗어나면 None.
    pub fn global_of(&self, member: usize, local: u64) -> Option<u64> {
        if member >= self.members.len() {
            return None;
        }
        let start = self.member_start(member)?;
        if local >= self.member_line_count(member) {
            return None;
        }
        Some(start + local)
    }

    /// 전체 위치 [start, start+count)의 (멤버, 멤버 내 줄) 목록을 반환한다.
    /// 확인된 범위까지만 반환한다 (확인됐지만 아직 읽을 수 없는 위치는 건너뛴다).
    pub fn resolve(&self, start: u64, count: u64) -> Vec<ConcatLine> {
        let confirmed = self.line_count();
        if start >= confirmed || count == 0 {
            return Vec::new();
        }
        let want = (confirmed - start).min(count);
        let mut out = Vec::with_capacity(want as usize);
        for g in start..start + want {
            if let Some((member, line)) = self.locate(g) {
                out.push(ConcatLine { member, line });
            }
        }
        out
    }

    /// 오름차순 전체 위치 목록을 (멤버, 멤버 내 줄)로 변환한다.
    /// 반환값은 positions와 같은 길이이며, 확인 범위 밖 위치는 None이다.
    pub fn resolve_many(&self, positions: &[u64]) -> Vec<Option<ConcatLine>> {
        positions
            .iter()
            .map(|&p| {
                self.locate(p)
                    .map(|(member, line)| ConcatLine { member, line })
            })
            .collect()
    }

    /// 멤버별 오름차순 줄 번호 목록을 전체 줄 번호 목록으로 옮긴다.
    /// 시작 위치를 알 수 없는 멤버(아직 누적 합이 확정되지 않은 뒤쪽)와
    /// 멤버의 확인된 줄 수를 넘는 줄은 건너뛴다 (검색·필터 결과 변환용).
    /// 멤버 순서 = 전체 순서이므로 결과도 전체 줄 번호 오름차순이다.
    pub fn map_positions(&self, per_member: &[Vec<u64>]) -> Vec<u64> {
        let mut out = Vec::new();
        for (m, lines) in per_member.iter().enumerate().take(self.members.len()) {
            let Some(start) = self.member_start(m) else {
                continue;
            };
            let confirmed = self.member_line_count(m);
            out.extend(
                lines
                    .iter()
                    .take_while(|&&l| l < confirmed)
                    .map(|&l| start + l),
            );
        }
        out
    }

    /// 멤버별 오류 목록을 반환한다 (멤버 번호, 메시지).
    pub fn member_errors(&self) -> Vec<(usize, String)> {
        self.errors
            .iter()
            .enumerate()
            .filter_map(|(i, e)| {
                e.lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone()
                    .map(|msg| (i, msg))
            })
            .collect()
    }
}

impl Drop for ConcatDoc {
    /// gz 해제 임시 파일을 정리한다.
    fn drop(&mut self) {
        for path in self.temp_paths.iter().flatten() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// 멤버별 compute_overview 결과를 합쳐 이어 보기 전체 개요를 만든다.
/// items는 (멤버 시작 전체 줄 번호, 멤버 개요) 목록으로 build() 완료 후 호출한다.
/// pos 구간은 멤버 구간을 전체 구간으로 비례 배분하고, 시간 분포는 같은 초
/// 버킷을 합산하되 first_line을 전체 줄 번호로 옮긴다.
pub fn combine_overviews(items: &[(u64, &Overview)]) -> Overview {
    let line_count: u64 = items.iter().map(|(_, o)| o.line_count).sum();
    if line_count == 0 {
        return Overview {
            line_count: 0,
            pos_error: Vec::new(),
            pos_warn: Vec::new(),
            seconds: Vec::new(),
            granularity_secs: 1,
        };
    }

    // pos 분포: 멤버의 구간 범위와 겹치는 전체 구간에 비례 배분한다
    let bins = (line_count as usize).clamp(1, POS_BINS);
    let total = line_count as u128;
    let bins_n = bins as u128;
    // 전체 구간 g가 덮는 전체 줄 범위
    let gbin = |g: u128| -> (u128, u128) {
        (
            (g * total).div_ceil(bins_n),
            ((g + 1) * total).div_ceil(bins_n),
        )
    };
    let mut acc_err = vec![0f64; bins];
    let mut acc_warn = vec![0f64; bins];
    for (start, ov) in items {
        let ml = ov.line_count as u128;
        let mb = ov.pos_error.len() as u128;
        if ml == 0 || mb == 0 {
            continue;
        }
        for b in 0..ov.pos_error.len() {
            let err = ov.pos_error[b] as f64;
            let warn = ov.pos_warn[b] as f64;
            if err == 0.0 && warn == 0.0 {
                continue;
            }
            // 멤버 구간 b가 덮는 멤버 내 줄 범위 [lo, hi) → 전체 [glo, ghi)
            let lo = (b as u128 * ml).div_ceil(mb);
            let hi = ((b as u128 + 1) * ml).div_ceil(mb);
            if hi <= lo {
                continue;
            }
            let glo = *start as u128 + lo;
            let ghi = *start as u128 + hi;
            let width = (ghi - glo) as f64;
            // 겹칠 수 있는 전체 구간 범위만 순회한다
            let g_first = (glo * bins_n / total) as usize;
            let g_last = (((ghi - 1).max(glo)) * bins_n / total).min(bins_n - 1) as usize;
            for g in g_first..=g_last {
                let (gl, gh) = gbin(g as u128);
                let ov_lo = glo.max(gl);
                let ov_hi = ghi.min(gh);
                if ov_hi <= ov_lo {
                    continue;
                }
                let share = (ov_hi - ov_lo) as f64 / width;
                acc_err[g] += err * share;
                acc_warn[g] += warn * share;
            }
        }
    }

    // 시간 분포: 같은 초 버킷을 합산하고 first_line은 전체 줄 번호로 옮긴다
    let mut secs: std::collections::BTreeMap<i64, SecBucket> = std::collections::BTreeMap::new();
    for (start, ov) in items {
        for b in &ov.seconds {
            let e = secs.entry(b.sec).or_insert(SecBucket {
                sec: b.sec,
                total: 0,
                error: 0,
                warn: 0,
                first_line: u64::MAX,
            });
            e.total = e.total.saturating_add(b.total);
            e.error = e.error.saturating_add(b.error);
            e.warn = e.warn.saturating_add(b.warn);
            e.first_line = e.first_line.min(start + b.first_line);
        }
    }

    Overview {
        line_count,
        pos_error: acc_err.iter().map(|v| v.round() as u32).collect(),
        pos_warn: acc_warn.iter().map(|v| v.round() as u32).collect(),
        seconds: secs.into_values().collect(),
        granularity_secs: items
            .iter()
            .map(|(_, o)| o.granularity_secs)
            .min()
            .unwrap_or(1)
            .max(1),
    }
}

/// 패턴 문자열에 와일드카드(* ? [)가 있는지 반환한다.
fn has_wildcards(s: &str) -> bool {
    s.contains('*') || s.contains('?') || s.contains('[')
}

/// 셸 glob 문자 클래스 [abc] [a-z] [!x] 한 개를 해석한다.
/// 반환값은 (문자 ch의 매치 여부, ']' 다음 위치)이며, ']'로 닫히지 않는
/// 잘못된 클래스면 None을 반환한다 (호출 측에서 '['를 리터럴로 취급).
fn class_match(pat: &[char], pi: usize, ch: char) -> Option<(bool, usize)> {
    let mut j = pi + 1;
    let mut neg = false;
    if j < pat.len() && (pat[j] == '!' || pat[j] == '^') {
        neg = true;
        j += 1;
    }
    // ']'가 처음 오면 리터럴 문자다
    let mut first = true;
    let mut matched = false;
    while j < pat.len() && (pat[j] != ']' || first) {
        first = false;
        if j + 2 < pat.len() && pat[j + 1] == '-' && pat[j + 2] != ']' {
            // 범위 a-z
            if pat[j] <= ch && ch <= pat[j + 2] {
                matched = true;
            }
            j += 3;
        } else {
            if pat[j] == ch {
                matched = true;
            }
            j += 1;
        }
    }
    if j >= pat.len() {
        return None;
    }
    Some((matched != neg, j + 1))
}

/// 셸 스타일 glob 패턴 매치: *는 임의 문자열, ?는 문자 하나, [..]는 문자 클래스.
/// 최대 한 개의 '*' 되돌아가기를 지원하는 표준 알고리즘이다.
fn glob_match(pat: &[char], name: &[char]) -> bool {
    let (mut pi, mut ni) = (0usize, 0usize);
    let (mut star_pi, mut star_ni) = (usize::MAX, 0usize);
    while ni < name.len() {
        if pi < pat.len() {
            match pat[pi] {
                '*' => {
                    star_pi = pi;
                    star_ni = ni;
                    pi += 1;
                    continue;
                }
                '?' => {
                    pi += 1;
                    ni += 1;
                    continue;
                }
                '[' => match class_match(pat, pi, name[ni]) {
                    Some((true, next)) => {
                        pi = next;
                        ni += 1;
                        continue;
                    }
                    Some((false, _)) => {}
                    // 잘못된 클래스는 '['를 리터럴로 취급한다
                    None => {
                        if name[ni] == '[' {
                            pi += 1;
                            ni += 1;
                            continue;
                        }
                    }
                },
                c => {
                    if c == name[ni] {
                        pi += 1;
                        ni += 1;
                        continue;
                    }
                }
            }
        }
        if star_pi != usize::MAX {
            star_ni += 1;
            ni = star_ni;
            pi = star_pi + 1;
            continue;
        }
        return false;
    }
    while pi < pat.len() && pat[pi] == '*' {
        pi += 1;
    }
    pi == pat.len()
}

/// 셸 스타일 패턴을 펼쳐 일치하는 일반 파일 목록을 이름순으로 반환한다.
///
/// - "~/..."는 홈 디렉터리로 확장한다.
/// - 와일드카드(* ? [abc] [a-z] [!x])는 파일 이름(마지막 세그먼트)에만
///   쓸 수 있고, 디렉터리 부분에 있으면 오류를 반환한다.
/// - 숨김 파일(점으로 시작하는 이름)은 패턴이 '.'으로 시작할 때만 맞춘다.
/// - 결과는 일반 파일만, 셸 glob처럼 바이트 순으로 정렬한다.
/// - 일치가 없으면 빈 목록을 반환한다.
pub fn expand_glob(pattern: &str) -> Result<Vec<PathBuf>> {
    if pattern.is_empty() {
        return Ok(Vec::new());
    }
    // ~ 확장 (맨 앞 "~" 또는 "~/")
    let expanded = if pattern == "~" || pattern.starts_with("~/") {
        let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
            return Err(Error::Glob("홈 디렉터리를 찾을 수 없습니다".to_string()));
        };
        let rest = pattern.strip_prefix("~/").unwrap_or("");
        home.join(rest).to_string_lossy().into_owned()
    } else {
        pattern.to_string()
    };
    let pattern = expanded.as_str();

    // 디렉터리/파일 이름 분리 (마지막 '/' 기준)
    let (dir_part, name_part) = match pattern.rfind('/') {
        Some(0) => ("/", &pattern[1..]),
        Some(i) => (&pattern[..i], &pattern[i + 1..]),
        None => ("", pattern),
    };
    if has_wildcards(dir_part) {
        return Err(Error::Glob(
            "디렉터리 부분에는 와일드카드를 쓸 수 없습니다".to_string(),
        ));
    }
    let dir = if dir_part.is_empty() {
        Path::new(".")
    } else {
        Path::new(dir_part)
    };
    if name_part.is_empty() {
        return Ok(Vec::new());
    }
    if !has_wildcards(name_part) {
        // 와일드카드가 없으면 해당 경로가 일반 파일인지만 확인한다
        let p = dir.join(name_part);
        return Ok(if std::fs::metadata(&p).is_ok_and(|m| m.is_file()) {
            vec![p]
        } else {
            Vec::new()
        });
    }

    let pat_chars: Vec<char> = name_part.chars().collect();
    let allow_hidden = name_part.starts_with('.');
    let entries = std::fs::read_dir(dir).map_err(|e| {
        Error::Glob(format!(
            "디렉터리를 열 수 없습니다 ('{}'): {e}",
            dir.display()
        ))
    })?;
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !allow_hidden && name.starts_with('.') {
            continue;
        }
        let name_chars: Vec<char> = name.chars().collect();
        if !glob_match(&pat_chars, &name_chars) {
            continue;
        }
        if entry.metadata().is_ok_and(|m| m.is_file()) {
            out.push(entry.path());
        }
    }
    out.sort();
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Matcher;
    use crate::search::{SearchOptions, search};
    use crate::{FilterRule, FilterSet, FilterSpec, RuleKind};
    use std::fs::File;
    use std::io::Write;
    use std::sync::atomic::AtomicU64 as StdAtomicU64;

    /// 테스트용 RAII 임시 파일 도우미.
    struct TempFile {
        path: PathBuf,
    }

    impl TempFile {
        fn new(prefix: &str, content: &[u8]) -> Self {
            static COUNTER: StdAtomicU64 = StdAtomicU64::new(0);
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "riffle_concat_test_{}_{}_{}.tmp",
                prefix,
                std::process::id(),
                id
            ));
            let mut f = File::create(&path).expect("임시 파일 생성 실패");
            f.write_all(content).expect("임시 파일 쓰기 실패");
            f.flush().expect("임시 파일 플러시 실패");
            TempFile { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    /// 임시 파일을 지연 소스로 열어 일반 멤버로 만든다.
    fn lazy_member(path: &Path) -> ConcatMember {
        let file = Arc::new(LogFile::open_lazy(path).expect("lazy 열기 실패"));
        ConcatMember {
            weight: file.source().len(),
            file,
            gz_source: None,
            temp_path: None,
        }
    }

    /// 내용 목록으로 임시 파일들을 만들고 이어 보기 문서를 인덱싱한다.
    fn build_doc(prefix: &str, contents: &[&[u8]]) -> (Vec<TempFile>, ConcatDoc) {
        let tmps: Vec<TempFile> = contents
            .iter()
            .enumerate()
            .map(|(i, c)| TempFile::new(&format!("{prefix}_{i}"), c))
            .collect();
        let members: Vec<ConcatMember> = tmps.iter().map(|t| lazy_member(t.path())).collect();
        let doc = ConcatDoc::new(members);
        doc.build(&AtomicBool::new(false), &mut |_| {})
            .expect("이어 보기 인덱싱 실패");
        (tmps, doc)
    }

    #[test]
    fn concat_line_count_is_sum_of_members() {
        // 각 파일의 wc -l: 3, 1(개행 없는 마지막 줄), 0, 2
        let (_t, doc) = build_doc(
            "sum",
            &[
                b"a\nb\nc\n".as_slice(),
                b"partial".as_slice(),
                b"".as_slice(),
                b"x\ny\n".as_slice(),
            ],
        );
        assert_eq!(doc.line_count(), 6);
        assert_eq!(doc.member_line_count(0), 3);
        assert_eq!(doc.member_line_count(1), 1);
        assert_eq!(doc.member_line_count(2), 0);
        assert_eq!(doc.member_line_count(3), 2);
        assert_eq!(doc.member_range(0), Some(0..3));
        assert_eq!(doc.member_range(1), Some(3..4));
        assert_eq!(doc.member_range(2), Some(4..4));
        assert_eq!(doc.member_range(3), Some(4..6));
        assert_eq!(doc.member_range(4), None);
    }

    #[test]
    fn concat_no_trailing_newline_boundary() {
        // 개행 없이 끝나는 파일의 마지막 줄과 다음 파일 첫 줄은 별도 줄이다
        let (_t, doc) = build_doc("nl", &[b"a\nnoeol".as_slice(), b"next\n".as_slice()]);
        assert_eq!(doc.line_count(), 3);
        let resolved = doc.resolve(0, 10);
        assert_eq!(
            resolved,
            vec![
                ConcatLine { member: 0, line: 0 },
                ConcatLine { member: 0, line: 1 },
                ConcatLine { member: 1, line: 0 },
            ]
        );
        let lines = doc.members()[1].read_lines(0, 1, None, None).unwrap();
        assert_eq!(lines[0].text, "next");
        let lines = doc.members()[0].read_lines(1, 1, None, None).unwrap();
        assert_eq!(lines[0].text, "noeol");
    }

    #[test]
    fn concat_locate_global_of_roundtrip() {
        let (_t, doc) = build_doc(
            "rt",
            &[
                b"a\nb\n".as_slice(),
                b"c".as_slice(),
                b"".as_slice(),
                b"d\ne\nf\n".as_slice(),
            ],
        );
        for (m, local) in [(0u32, 0), (0, 1), (1, 0), (3, 0), (3, 2)] {
            let g = doc.global_of(m as usize, local).expect("global_of 실패");
            assert_eq!(doc.locate(g), Some((m, local)), "m={m} local={local}");
        }
        // 빈 멤버와 범위 밖
        assert_eq!(doc.global_of(2, 0), None);
        assert_eq!(doc.global_of(3, 3), None);
        assert_eq!(doc.global_of(9, 0), None);
        assert_eq!(doc.locate(6), None);
    }

    #[test]
    fn concat_resolve_across_boundary() {
        let (_t, doc) = build_doc(
            "rs",
            &[
                b"a\nb\n".as_slice(),
                b"c\nd\n".as_slice(),
                b"e\n".as_slice(),
            ],
        );
        // 멤버 경계를 넘는 연속 범위
        let got = doc.resolve(1, 3);
        assert_eq!(
            got,
            vec![
                ConcatLine { member: 0, line: 1 },
                ConcatLine { member: 1, line: 0 },
                ConcatLine { member: 1, line: 1 },
            ]
        );
        // 끝을 넘는 요청은 확인된 것까지만
        assert_eq!(doc.resolve(3, 100).len(), 2);
        assert!(doc.resolve(5, 1).is_empty());
        // resolve_many는 None을 채운다
        assert_eq!(
            doc.resolve_many(&[0, 4, 9]),
            vec![
                Some(ConcatLine { member: 0, line: 0 }),
                Some(ConcatLine { member: 2, line: 0 }),
                None,
            ]
        );
    }

    #[test]
    fn concat_search_results_are_member_offsets() {
        let (_t, doc) = build_doc(
            "se",
            &[
                b"ERROR a\nok\n".as_slice(),
                b"ok\nERROR b\n".as_slice(),
                b"ERROR c\n".as_slice(),
            ],
        );
        let matcher = Matcher::new(
            "ERROR",
            SearchOptions {
                regex: false,
                case_sensitive: true,
            },
        )
        .unwrap();
        let cancel = AtomicBool::new(false);
        let mut per_member: Vec<Vec<u64>> = vec![Vec::new(); doc.member_count()];
        for (m, f) in doc.members().iter().enumerate() {
            search(
                f,
                &matcher,
                &cancel,
                &mut |b| per_member[m].extend_from_slice(b),
                &mut |_| {},
            )
            .expect("검색 실패");
        }
        let mapped = doc.map_positions(&per_member);
        // 멤버 시작 오프셋 0, 2, 4 → 전체 위치 0, 3, 4
        assert_eq!(mapped, vec![0, 3, 4]);
        assert!(mapped.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn concat_filter_results_are_member_offsets() {
        let (_t, doc) = build_doc(
            "fi",
            &[b"a WARN x\n".as_slice(), b"b WARN y\nc\n".as_slice()],
        );
        let spec = FilterSpec {
            rules: vec![FilterRule {
                pattern: "WARN".to_string(),
                options: SearchOptions {
                    regex: false,
                    case_sensitive: true,
                },
                kind: RuleKind::Include,
                enabled: true,
                field: None,
            }],
            combine: crate::Combine::Or,
            levels: Vec::new(),
        };
        let set = FilterSet::new(&spec, None).unwrap();
        let cancel = AtomicBool::new(false);
        let mut per_member: Vec<Vec<u64>> = vec![Vec::new(); doc.member_count()];
        for (m, f) in doc.members().iter().enumerate() {
            crate::filter_scan(
                f,
                &set,
                &cancel,
                &mut |b| per_member[m].extend_from_slice(b),
                &mut |_| {},
            )
            .expect("필터 실패");
        }
        let mapped = doc.map_positions(&per_member);
        assert_eq!(mapped, vec![0, 1]);
    }

    #[test]
    fn concat_gz_member() {
        use flate2::Compression;
        use flate2::write::GzEncoder;
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(b"gz a\ngz b\n").expect("gzip 압축 실패");
        let gz_bytes = enc.finish().expect("gzip 종료 실패");
        let gz_tmp = TempFile::new("gz", &gz_bytes);
        let plain = TempFile::new("pl", b"pl a\n");

        let (f, src, tp) = crate::open_gzip_lazy(gz_tmp.path()).expect("gz lazy 열기 실패");
        let members = vec![
            lazy_member(plain.path()),
            ConcatMember {
                file: Arc::new(f),
                gz_source: Some(src),
                temp_path: Some(tp),
                weight: gz_bytes.len() as u64,
            },
        ];
        let doc = ConcatDoc::new(members);
        doc.build(&AtomicBool::new(false), &mut |_| {})
            .expect("인덱싱 실패");
        assert_eq!(doc.line_count(), 3);
        assert_eq!(
            doc.resolve(0, 10),
            vec![
                ConcatLine { member: 0, line: 0 },
                ConcatLine { member: 1, line: 0 },
                ConcatLine { member: 1, line: 1 },
            ]
        );
        let lines = doc.members()[1].read_lines(0, 2, None, None).unwrap();
        assert_eq!(lines[0].text, "gz a");
        assert_eq!(lines[1].text, "gz b");
    }

    #[test]
    fn concat_line_count_monotonic_during_build() {
        // 멤버가 많은 문서를 백그라운드로 인덱싱하며 line_count가 단조 증가하는지 본다
        let tmps: Vec<TempFile> = (0..40)
            .map(|i| TempFile::new(&format!("mo_{i}"), format!("l{i}\nl{i}b\n").as_bytes()))
            .collect();
        let members: Vec<ConcatMember> = tmps.iter().map(|t| lazy_member(t.path())).collect();
        let doc = Arc::new(ConcatDoc::new(members));
        let d = doc.clone();
        let handle = std::thread::spawn(move || d.build(&AtomicBool::new(false), &mut |_| {}));
        let mut prev = 0u64;
        while !doc.is_done() {
            let c = doc.line_count();
            assert!(c >= prev, "line_count 감소: {prev} -> {c}");
            prev = c;
            std::thread::yield_now();
        }
        handle.join().unwrap().expect("인덱싱 실패");
        assert_eq!(doc.line_count(), 80);
    }

    #[test]
    fn concat_cancel_stops_early() {
        let tmps: Vec<TempFile> = (0..8)
            .map(|i| TempFile::new(&format!("cc_{i}"), b"x\n"))
            .collect();
        let members: Vec<ConcatMember> = tmps.iter().map(|t| lazy_member(t.path())).collect();
        let doc = ConcatDoc::new(members);
        // 취소된 상태로 시작하면 처리하지 않고 끝난다
        doc.build(&AtomicBool::new(true), &mut |_| {})
            .expect("인덱싱 실패");
        assert!(doc.is_done());
        assert!(doc.line_count() < 8);
        // 취소되지 않은 빌드는 전체를 인덱싱한다
        let doc2 = ConcatDoc::new(tmps.iter().map(|t| lazy_member(t.path())).collect());
        doc2.build(&AtomicBool::new(false), &mut |_| {})
            .expect("인덱싱 실패");
        assert_eq!(doc2.line_count(), 8);
    }

    #[test]
    fn concat_many_members_no_fd_exhaustion() {
        // fd 상한(기본 256)보다 많은 멤버도 lazy 소스로 열 수 있어야 한다
        let tmps: Vec<TempFile> = (0..300)
            .map(|i| TempFile::new(&format!("fd_{i:04}"), b"one line\n"))
            .collect();
        let members: Vec<ConcatMember> = tmps.iter().map(|t| lazy_member(t.path())).collect();
        let doc = ConcatDoc::new(members);
        doc.build(&AtomicBool::new(false), &mut |_| {})
            .expect("인덱싱 실패");
        assert_eq!(doc.line_count(), 300);
        assert_eq!(doc.locate(299), Some((299, 0)));
        let lines = doc.members()[299].read_lines(0, 1, None, None).unwrap();
        assert_eq!(lines[0].text, "one line");
    }

    #[test]
    fn concat_member_error_keeps_partial() {
        // 손상된 gzip 멤버는 오류로 기록하고 부분 결과를 남긴다
        let plain = TempFile::new("ok", b"ok\n");
        // gzip 매직만 있고 나머지가 손상된 파일
        let mut bad = vec![0x1f, 0x8b];
        bad.extend_from_slice(&[0u8; 64]);
        let bad_gz = TempFile::new("bad", &bad);
        let (f, src, tp) = crate::open_gzip_lazy(bad_gz.path()).expect("gz lazy 열기 실패");
        let members = vec![
            lazy_member(plain.path()),
            ConcatMember {
                file: Arc::new(f),
                gz_source: Some(src),
                temp_path: Some(tp),
                weight: bad.len() as u64,
            },
            lazy_member(plain.path()),
        ];
        let doc = ConcatDoc::new(members);
        doc.build(&AtomicBool::new(false), &mut |_| {})
            .expect("인덱싱 실패");
        let errs = doc.member_errors();
        assert_eq!(errs.len(), 1);
        assert_eq!(errs[0].0, 1);
        // 멤버 1은 오류지만 0줄로 확정돼 멤버 2의 오프셋은 계산된다
        assert_eq!(doc.member_range(2), Some(1..2));
        assert_eq!(doc.line_count(), 2);
    }

    #[test]
    fn concat_overview_combine() {
        // 멤버별 개요를 합치면 위치 구간은 비례 배분되고 시간 버킷은 first_line이 전체 번호다
        let (_t, doc) = build_doc(
            "ov",
            &[
                b"2026-11-12T00:00:00Z INFO a\n2026-11-12T00:00:01Z ERROR b\n".as_slice(),
                b"2026-11-12T00:00:01Z WARN c\n2026-11-12T00:00:02Z INFO d\n".as_slice(),
            ],
        );
        let ctx = crate::TsContext {
            local_offset_minutes: 0,
            default_year: 2026,
        };
        let cancel = AtomicBool::new(false);
        let mut items: Vec<(u64, Overview)> = Vec::new();
        for (m, f) in doc.members().iter().enumerate() {
            let ov = crate::compute_overview(f, &ctx, &cancel, &mut |_| {})
                .expect("개요 실패")
                .expect("취소 아님");
            items.push((doc.member_start(m).unwrap(), ov));
        }
        let items_ref: Vec<(u64, &Overview)> = items.iter().map(|(s, o)| (*s, o)).collect();
        let ov = combine_overviews(&items_ref);
        assert_eq!(ov.line_count, 4);
        assert_eq!(ov.pos_error.iter().map(|&v| v as u64).sum::<u64>(), 1);
        assert_eq!(ov.pos_warn.iter().map(|&v| v as u64).sum::<u64>(), 1);
        assert_eq!(ov.seconds.len(), 3);
        // 0초 버킷의 first_line은 전체 0, 1초 버킷은 멤버0 줄1 vs 멤버1 줄0(전체 2) 중 작은 값
        assert_eq!(ov.seconds[0].first_line, 0);
        assert_eq!(ov.seconds[1].first_line, 1);
        assert_eq!(ov.seconds[2].first_line, 3);
    }

    // ---------- expand_glob 테스트 ----------

    /// 테스트용 임시 디렉터리.
    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: StdAtomicU64 = StdAtomicU64::new(0);
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "riffle_glob_{}_{}_{}",
                tag,
                std::process::id(),
                id
            ));
            std::fs::create_dir_all(&path).expect("임시 디렉터리 생성 실패");
            TempDir { path }
        }

        fn file(&self, name: &str, content: &[u8]) {
            std::fs::write(self.path.join(name), content).expect("임시 파일 쓰기 실패");
        }

        fn names(&self, pattern: &str) -> Vec<String> {
            expand_glob(pattern)
                .unwrap_or_else(|e| panic!("expand_glob 실패: {e}"))
                .iter()
                .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
                .collect()
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn glob_star_question_and_class() {
        let dir = TempDir::new("cls");
        dir.file("a1.log", b"");
        dir.file("a2.log", b"");
        dir.file("b1.log", b"");
        dir.file("ab.log", b"");
        dir.file("a1.txt", b"");
        std::fs::create_dir(dir.path.join("sub.log")).unwrap();

        let p = dir.path.join("*.log").to_string_lossy().into_owned();
        assert_eq!(dir.names(&p), vec!["a1.log", "a2.log", "ab.log", "b1.log"]);

        let p = dir.path.join("a?.log").to_string_lossy().into_owned();
        assert_eq!(dir.names(&p), vec!["a1.log", "a2.log", "ab.log"]);

        let p = dir.path.join("a[12].log").to_string_lossy().into_owned();
        assert_eq!(dir.names(&p), vec!["a1.log", "a2.log"]);

        let p = dir.path.join("[ab]1.log").to_string_lossy().into_owned();
        assert_eq!(dir.names(&p), vec!["a1.log", "b1.log"]);

        let p = dir.path.join("a[!1].log").to_string_lossy().into_owned();
        assert_eq!(dir.names(&p), vec!["a2.log", "ab.log"]);

        // 디렉터리(sub.log)는 일반 파일이 아니라 결과에서 빠진다
        let p = dir.path.join("*.txt").to_string_lossy().into_owned();
        assert_eq!(dir.names(&p), vec!["a1.txt"]);
    }

    #[test]
    fn glob_hidden_files() {
        let dir = TempDir::new("hid");
        dir.file("a.log", b"");
        dir.file(".hidden.log", b"");

        // 숨김 파일은 패턴이 '.'으로 시작할 때만 맞춘다
        let p = dir.path.join("*.log").to_string_lossy().into_owned();
        assert_eq!(dir.names(&p), vec!["a.log"]);

        let p = dir.path.join(".*.log").to_string_lossy().into_owned();
        assert_eq!(dir.names(&p), vec![".hidden.log"]);
    }

    #[test]
    fn glob_no_match_returns_empty() {
        let dir = TempDir::new("nomatch");
        dir.file("a.log", b"");
        let p = dir.path.join("zzz*").to_string_lossy().into_owned();
        assert!(dir.names(&p).is_empty());
        // 와일드카드 없는 경로는 존재할 때만 반환된다
        let p = dir.path.join("a.log").to_string_lossy().into_owned();
        assert_eq!(dir.names(&p), vec!["a.log"]);
        let p = dir.path.join("gone.log").to_string_lossy().into_owned();
        assert!(dir.names(&p).is_empty());
    }

    #[test]
    fn glob_dir_wildcard_is_error() {
        let dir = TempDir::new("dirwild");
        dir.file("a.log", b"");
        let p = dir
            .path
            .parent()
            .unwrap()
            .join("riffle_glob_dirwild*")
            .join("*.log")
            .to_string_lossy()
            .into_owned();
        let err = expand_glob(&p).expect_err("디렉터리 와일드카드는 오류여야 함");
        assert!(err.to_string().contains("와일드카드"));

        let p = dir
            .path
            .join("[abc]")
            .join("x")
            .to_string_lossy()
            .into_owned();
        assert!(expand_glob(&p).is_err());
    }

    #[test]
    fn glob_tilde_expands_home() {
        // ~/ 존재하지 않는 패턴은 홈 아래를 보고 빈 목록을 반환한다
        let got = expand_glob("~/definitely_no_such_riffle_file_xyz*").unwrap();
        assert!(got.is_empty());
        // 실제 홈 파일을 glob으로 찾아보는 테스트는 환경 의존이라 생략한다
    }

    #[test]
    fn glob_match_unit() {
        let m = |p: &str, n: &str| {
            glob_match(
                &p.chars().collect::<Vec<_>>(),
                &n.chars().collect::<Vec<_>>(),
            )
        };
        assert!(m("*.log", "a.log"));
        assert!(m("*", "anything"));
        assert!(m("a*b*c", "abc"));
        assert!(m("a*b*c", "a_b_c"));
        assert!(!m("a*b*c", "ab"));
        assert!(m("?", "x"));
        assert!(!m("?", "xy"));
        assert!(m("[a-c]", "b"));
        assert!(!m("[a-c]", "d"));
        assert!(m("[!a-c]", "d"));
        assert!(!m("[!a-c]", "b"));
        assert!(m("[a-]", "a"));
        assert!(m("[a-]", "-"));
        // 닫히지 않은 클래스는 리터럴 '['
        assert!(m("a[", "a["));
        assert!(!m("a[", "ab"));
        // 한글 이름
        assert!(m("로그*", "로그파일"));
        assert!(m("로?", "로그"));
    }
}
