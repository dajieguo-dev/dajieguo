//! 模型方案预设（借鉴 magpie `internal/profile`）。
//!
//! 把常用的默认模型、思考强度、规划/执行模型配对、任务路由和隐私脱敏开关保存成一个具名方案
//! （例如「强力架构」「日常省钱」「本地隐私」），一键切换。

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::llm::{ModelRef, ReasoningEffort};
use crate::settings::PlanModeConfig;

/// 一个具名模型方案。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelProfile {
    pub id: String,
    pub name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_model: Option<ModelRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<PlanModeConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub routing_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub privacy_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<DateTime<Utc>>,
}
