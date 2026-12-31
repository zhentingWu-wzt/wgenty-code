//! 飞书（Feishu / Lark）IM connector 协议栈。
//!
//! 模块划分：
//! - [`proto`]：手写 protobuf 编解码的 `pbbp2.Frame`（长连接二进制帧）
//! - [`endpoint`]：握手端点、tenant token 与 bot open_id 的 HTTP 客户端
//! - [`protocol`]：事件 payload → 入站消息 / 卡片回调的解析
//! - [`client`]：长连接主循环（心跳、拼包、ACK 回写、重连退避）

/// 飞书 Open API 默认 base URL。
pub const API_BASE: &str = endpoint::DEFAULT_API_BASE;

pub mod client;
pub mod endpoint;
pub mod proto;
pub mod protocol;
