//! simple-tray-host 的 JSON Lines 协议：父进程与宿主之间以换行分隔的单行 JSON 消息。
//! 只建模本程序用到的消息；宿主发来的其余消息无法解析时按未知消息处理，不影响其余收发

use std::fmt;

use serde::{Deserialize, Serialize};

/// 单条消息的字节上限，与宿主的 64 KiB 限制一致：超出即被宿主丢弃，因此发送前就拒绝
pub(crate) const MAX_LINE_BYTES: usize = 64 * 1024;

/// 父进程经 stdin 发给宿主的消息
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub(crate) enum ParentMessage {
    /// 弹出系统通知，宿主派发后回执 Ack
    Notify {
        id: String,
        title: String,
        body: String,
        /// 通知大图标的文件系统绝对路径，省略时用系统默认图标
        #[serde(skip_serializing_if = "Option::is_none")]
        icon: Option<String>,
        /// Windows WinRT Toast 在操作中心的停留时长（毫秒）；省略或 0 用系统默认，宿主在其他通知路径忽略
        #[serde(rename = "expireAfter", skip_serializing_if = "Option::is_none")]
        expire_after: Option<u32>,
    },
    /// 原地更新已存在菜单项的勾选态，宿主更新后回执 Ack。
    /// 标识是目标菜单项的标识，回执原样回传它，因此同一菜单项在途的更新必须串行
    Update { id: String, checked: bool },
    /// 请求宿主平稳退出，没有回执
    Shutdown,
}

/// 宿主经 stdout 发给父进程的消息
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub(crate) enum HostMessage {
    /// 宿主就绪：必定是宿主发来的首条消息
    Ready { pid: u32, protocol: u32 },
    /// 菜单项被点击；复选项附带点击后的最新勾选态，普通动作项没有该字段
    Click {
        id: String,
        #[serde(default)]
        checked: Option<bool>,
    },
    /// 请求处理确认：reference 为被确认的指令，id 原样回传请求标识
    Ack {
        #[serde(rename = "ref")]
        reference: AckRef,
        id: String,
    },
    /// 错误报告；fatal 为真表示宿主即将退出
    Error {
        code: String,
        message: String,
        fatal: bool,
    },
}

/// 回执所确认的指令。本程序不下发 setLocale，识别它的回执只是为了不让该行被当成未知消息
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum AckRef {
    Notify,
    Update,
    SetLocale,
}

/// 消息无法发给宿主
#[derive(Debug)]
pub(crate) enum EncodeError {
    Json(serde_json::Error),
    /// 行内容超过宿主单条上限，携带实际字节数
    TooLarge(usize),
}

impl From<serde_json::Error> for EncodeError {
    fn from(error: serde_json::Error) -> Self {
        Self::Json(error)
    }
}

impl fmt::Display for EncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Json(error) => write!(f, "序列化宿主消息失败: {}", error),
            Self::TooLarge(bytes) => {
                write!(
                    f,
                    "消息 {} 字节，超过宿主单条上限 {} 字节",
                    bytes, MAX_LINE_BYTES
                )
            }
        }
    }
}

impl ParentMessage {
    /// 需要回执的消息所携带的请求标识：宿主回执时原样回传，用来找到对应的等待方
    pub(crate) fn request_id(&self) -> Option<&str> {
        match self {
            Self::Notify { id, .. } | Self::Update { id, .. } => Some(id),
            Self::Shutdown => None,
        }
    }

    /// 编码为可写入 stdin 的一行：单行 JSON 加结尾换行符
    pub(crate) fn encode_line(&self) -> Result<String, EncodeError> {
        let mut line = serde_json::to_string(self)?;
        // 上限按行内容计、不含结尾换行符，与宿主的判定一致
        if line.len() > MAX_LINE_BYTES {
            return Err(EncodeError::TooLarge(line.len()));
        }
        line.push('\n');
        Ok(line)
    }
}

impl HostMessage {
    /// 解析宿主发来的一行
    pub(crate) fn decode_line(line: &str) -> serde_json::Result<Self> {
        serde_json::from_str(line)
    }
}
