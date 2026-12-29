use crate::llm::LlmError;

/// 错误文案要说用户的语言，所以 Display 手写、走 `t!`，不用 thiserror 的属性（属性里只能是字面量）。
#[derive(Debug)]
pub enum Error {
    Msg(String),
    Io(std::io::Error),
    Json(serde_json::Error),
    Llm(LlmError),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Msg(m) => f.write_str(m),
            Self::Io(e) => f.write_str(&::djg_l10n::t!("IO 错误：{e}"; e: e)),
            Self::Json(e) => f.write_str(&::djg_l10n::t!("JSON 错误：{e}"; e: e)),
            Self::Llm(e) => std::fmt::Display::fmt(e, f),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            Self::Json(e) => Some(e),
            Self::Llm(e) => e.source(),
            Self::Msg(_) => None,
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Self::Json(e)
    }
}

impl From<LlmError> for Error {
    fn from(e: LlmError) -> Self {
        Self::Llm(e)
    }
}

impl Error {
    pub fn msg(s: impl Into<String>) -> Self {
        Error::Msg(s.into())
    }
}

pub type Result<T, E = Error> = std::result::Result<T, E>;
