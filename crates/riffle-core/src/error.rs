use thiserror::Error;

/// Riffle 코어 에러 타입
#[derive(Debug, Error)]
pub enum Error {
    #[error("I/O 오류: {0}")]
    Io(#[from] std::io::Error),
    #[error("잘못된 검색어: {0}")]
    InvalidQuery(String),
    #[error("gzip 압축 스트림 오류: {0}")]
    Gzip(String),
    #[error("범위가 너무 큽니다 (최대 {limit} 바이트)")]
    TooLarge { limit: u64 },
    #[error("에이전트 인덱스 채택 실패: {0}")]
    IndexAdopt(String),
    #[error("glob 패턴 오류: {0}")]
    Glob(String),
}

/// Riffle 코어 Result 타입 별칭
pub type Result<T> = std::result::Result<T, Error>;
