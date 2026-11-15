//! Six-layer error code table — the single source of truth (R18, V16).
//!
//! Segments: 1xxx compatibility, 2xxx validation, 3xxx gate, 4xxx storage,
//! 5xxx communication, 6xxx debugging. Within a segment, tens group the function.
//! `docs/error-codes.md` is generated from `ERROR_TABLE` (see examples/gen_docs.rs).

use serde::Serialize;
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Layer {
    Compat,
    Validate,
    Gate,
    Store,
    Comm,
    Debug,
}

impl Layer {
    pub const fn from_code(code: u16) -> Option<Layer> {
        match code / 1000 {
            1 => Some(Layer::Compat),
            2 => Some(Layer::Validate),
            3 => Some(Layer::Gate),
            4 => Some(Layer::Store),
            5 => Some(Layer::Comm),
            6 => Some(Layer::Debug),
            _ => None,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Layer::Compat => "兼容层",
            Layer::Validate => "校验层",
            Layer::Gate => "门禁层",
            Layer::Store => "存储层",
            Layer::Comm => "通信层",
            Layer::Debug => "调试层",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Severity {
    Info,
    Warn,
    Error,
    Fatal,
}

impl Severity {
    pub const fn label(self) -> &'static str {
        match self {
            Severity::Info => "INFO",
            Severity::Warn => "WARN",
            Severity::Error => "ERROR",
            Severity::Fatal => "FATAL",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct ErrorDef {
    pub code: u16,
    pub layer: Layer,
    pub severity: Severity,
    pub meaning: &'static str,
    pub action: &'static str,
}

/// The one table every layer reports through (R18). Do not invent codes elsewhere.
pub const ERROR_TABLE: &[ErrorDef] = &[
    // ---- 1xxx compatibility layer ----
    ErrorDef { code: 1001, layer: Layer::Compat, severity: Severity::Warn, meaning: "帧超过 256 字节上限，已丢弃", action: "检查发送端分帧与载荷长度；遥测帧建议 ≤64 字节、命令帧 ≤32 字节" },
    ErrorDef { code: 1002, layer: Layer::Compat, severity: Severity::Warn, meaning: "非法 COBS 序列，已丢弃当前帧", action: "检查链路干扰与波特率设置；等待下一个 0x00 重新对齐" },
    ErrorDef { code: 1003, layer: Layer::Compat, severity: Severity::Warn, meaning: "CRC16 校验失败，已丢弃当前帧", action: "检查线路质量、波特率与流控设置；确认阻塞是否由固件侧 CRC 覆盖范围引起" },
    ErrorDef { code: 1004, layer: Layer::Compat, severity: Severity::Warn, meaning: "帧过短（CRC 之前无载荷）", action: "检查发送端是否发出发送空帧" },
    ErrorDef { code: 1005, layer: Layer::Compat, severity: Severity::Error, meaning: "协议版本不匹配", action: "核对固件与上位机的协议版本，升级其中一方" },
    ErrorDef { code: 1006, layer: Layer::Compat, severity: Severity::Info, meaning: "L2 帧内结构尚未冻结（附录 A 草案），仅可用模拟链路", action: "等待附录 A 冻结后切换到真实业务帧" },
    ErrorDef { code: 1007, layer: Layer::Compat, severity: Severity::Warn, meaning: "L2 帧格式错误（长度/命令字/参数 ID/值类型非法）", action: "检查固件与上位机的附录 A 版本是否一致，核对命令字与载荷长度" },

    // ---- 2xxx validation layer ----
    ErrorDef { code: 2001, layer: Layer::Validate, severity: Severity::Warn, meaning: "上行值越界/非法，已打「非法」标记后放行", action: "曲线以异色绘制，保留原始值；检查传感器与参数表范围" },
    ErrorDef { code: 2002, layer: Layer::Validate, severity: Severity::Error, meaning: "下行值越界/非法，已拒绝下发", action: "按参数元数据表修正取值后重试" },
    ErrorDef { code: 2003, layer: Layer::Validate, severity: Severity::Error, meaning: "当前设备状态不允许该操作", action: "查看设备状态机；等待状态切换后重试" },
    ErrorDef { code: 2004, layer: Layer::Validate, severity: Severity::Error, meaning: "设备不支持该参数（REJECT_UNSUPPORTED_PARAM）", action: "检查参数 ID 与固件能力，必要时更新参数表" },
    ErrorDef { code: 2005, layer: Layer::Validate, severity: Severity::Error, meaning: "该参数不支持持久化（REJECT_NOT_PERSISTABLE）", action: "运行参数仅写 RAM，不要执行保存到 Flash 的操作" },
    ErrorDef { code: 2006, layer: Layer::Validate, severity: Severity::Error, meaning: "未定义的设备状态，已按「故障」处理", action: "检查协议版本与固件状态上报" },
    ErrorDef { code: 2007, layer: Layer::Validate, severity: Severity::Error, meaning: "数据类型或取值非法", action: "按参数元数据表的数据类型/枚举修正" },
    ErrorDef { code: 2008, layer: Layer::Validate, severity: Severity::Error, meaning: "参数元数据表不合法（ID/范围/默认值/枚举不自洽）", action: "按自检报告逐项修正参数表；修改参数表后无需改代码" },
    ErrorDef { code: 2009, layer: Layer::Validate, severity: Severity::Info, meaning: "设备已接受动作，正在执行（结果码 6 进行中）", action: "等待完成帧（0x43）；零偏校准上限 10 秒" },
    ErrorDef { code: 2010, layer: Layer::Validate, severity: Severity::Warn, meaning: "设备忙，本次请求未执行（结果码 9）", action: "稍后重试，避免连续下发；检查是否有未完成的动作命令" },

    // ---- 3xxx gate layer ----
    ErrorDef { code: 3001, layer: Layer::Gate, severity: Severity::Fatal, meaning: "门禁规则文件解析失败，拒绝启动", action: "按错误指出的文件与行列号修正规则文件后重启" },
    ErrorDef { code: 3002, layer: Layer::Gate, severity: Severity::Error, meaning: "违背门禁规则，操作被拒绝", action: "按门禁规则调整参数或操作范围" },
    ErrorDef { code: 3003, layer: Layer::Gate, severity: Severity::Error, meaning: "门禁规则为只读配置，禁止通过 UI/API 修改", action: "由维护者直接编辑配置文件并重启" },
    ErrorDef { code: 3004, layer: Layer::Gate, severity: Severity::Fatal, meaning: "门禁规则校验和不匹配，拒绝启动", action: "执行 `bt-debugd gate seal` 重算 crc32 后重启" },
    ErrorDef { code: 3005, layer: Layer::Gate, severity: Severity::Fatal, meaning: "门禁规则叠加时下层试图放宽上层，拒绝启动", action: "按报出的文件与规则修正；下层只能收紧" },

    // ---- 4xxx storage layer ----
    ErrorDef { code: 4001, layer: Layer::Store, severity: Severity::Error, meaning: "配置写入失败（磁盘满或权限不足），旧文件保持不变", action: "清理磁盘空间或检查目录权限后重试" },
    ErrorDef { code: 4002, layer: Layer::Store, severity: Severity::Warn, meaning: "主文件损坏，已切换备份并回拷主文件", action: "查看日志定位损坏原因；检查磁盘与断电情况" },
    ErrorDef { code: 4003, layer: Layer::Store, severity: Severity::Fatal, meaning: "主备文件均损坏，需恢复出厂", action: "在界面确认恢复出厂；设备端参数不会改变" },
    ErrorDef { code: 4004, layer: Layer::Store, severity: Severity::Error, meaning: "schema 版本高于当前软件支持", action: "升级上位机，或使用对应的旧版本打开" },
    ErrorDef { code: 4005, layer: Layer::Store, severity: Severity::Error, meaning: "schema 迁移失败", action: "保留原文件并联系维护者；不要覆盖原文件" },
    ErrorDef { code: 4006, layer: Layer::Store, severity: Severity::Error, meaning: "导入/导出失败", action: "检查 zip 包完整性与目标目录权限" },

    // ---- 5xxx communication layer ----
    ErrorDef { code: 5001, layer: Layer::Comm, severity: Severity::Error, meaning: "token 校验失败，连接被拒绝", action: "从 runtime.json 重新获取 token；确认未泄露给其他进程" },
    ErrorDef { code: 5002, layer: Layer::Comm, severity: Severity::Error, meaning: "Origin 不在白名单，连接被拒绝", action: "仅允许 http://127.0.0.1:<port> 与 http://localhost:<port>" },
    ErrorDef { code: 5003, layer: Layer::Comm, severity: Severity::Fatal, meaning: "端口绑定失败", action: "检查端口占用；确认只绑定 127.0.0.1" },
    ErrorDef { code: 5004, layer: Layer::Comm, severity: Severity::Error, meaning: "串口打开失败", action: "确认 COM 口存在、未被其他程序占用、蓝牙已配对" },
    ErrorDef { code: 5005, layer: Layer::Comm, severity: Severity::Warn, meaning: "串口链路断开", action: "按自动重连序列重试；端口消失时手动重新选择" },
    ErrorDef { code: 5006, layer: Layer::Comm, severity: Severity::Warn, meaning: "心跳超时，判定断联", action: "检查设备供电与蓝牙链路；等待重连或手动重连" },
    ErrorDef { code: 5007, layer: Layer::Comm, severity: Severity::Info, meaning: "后端已在运行（单实例互斥量已存在）", action: "使用现有实例；如需重启请先执行 stop" },
    ErrorDef { code: 5008, layer: Layer::Comm, severity: Severity::Error, meaning: "写入串口失败", action: "检查链路状态；断开后重连" },
    ErrorDef { code: 5009, layer: Layer::Comm, severity: Severity::Warn, meaning: "未连接设备，操作未执行", action: "先选择 COM 口并完成连接" },
    ErrorDef { code: 5010, layer: Layer::Comm, severity: Severity::Warn, meaning: "建链超时", action: "确认模块已上电、已配对；端口消失时重新选择" },

    // ---- 6xxx debug layer ----
    ErrorDef { code: 6001, layer: Layer::Debug, severity: Severity::Error, meaning: "自检失败", action: "按自检报告中的失败项修复后重试" },
    ErrorDef { code: 6002, layer: Layer::Debug, severity: Severity::Error, meaning: "CLI 命令执行失败", action: "检查参数与 runtime.json；确认后端在运行" },
    ErrorDef { code: 6003, layer: Layer::Debug, severity: Severity::Warn, meaning: "调试日志已禁用或不可用", action: "确认调试日志开关与内存缓冲容量" },
    ErrorDef { code: 6004, layer: Layer::Debug, severity: Severity::Warn, meaning: "字节注入请求被拒绝", action: "检查 hex 字符串格式与单次注入长度" },
];

/// Look up a code. Unknown codes are an implementation defect: callers must not invent codes.
pub fn lookup(code: u16) -> Option<&'static ErrorDef> {
    ERROR_TABLE.iter().find(|d| d.code == code)
}

/// Structured error carried across layers and to the UI. The UI shows `message` only,
/// never a stack trace (R18, V16).
#[derive(Debug, Clone, Error, Serialize)]
#[error("{code} {message}")]
pub struct AppError {
    pub code: u16,
    #[serde(skip)]
    pub layer: Layer,
    pub message: &'static str,
    pub action: &'static str,
}

impl AppError {
    pub fn new(code: u16) -> Self {
        let def = lookup(code)
            .unwrap_or_else(|| panic!("unknown error code {code}: add it to ERROR_TABLE"));
        Self { code, layer: def.layer, message: def.meaning, action: def.action }
    }
}

macro_rules! codes {
    ($($name:ident = $code:expr;)*) => {
        $(pub const $name: u16 = $code;)*
    };
}

codes! {
    FRAME_TOO_LONG = 1001;
    FRAME_BAD_COBS = 1002;
    FRAME_BAD_CRC = 1003;
    FRAME_TOO_SHORT = 1004;
    PROTOCOL_VERSION_MISMATCH = 1005;
    L2_NOT_FROZEN = 1006;
    L2_FRAME_FORMAT = 1007;

    UPSTREAM_OUT_OF_RANGE = 2001;
    DOWNSTREAM_OUT_OF_RANGE = 2002;
    STATE_NOT_ALLOWED = 2003;
    UNSUPPORTED_PARAM = 2004;
    NOT_PERSISTABLE = 2005;
    UNKNOWN_DEVICE_STATE = 2006;
    ILLEGAL_VALUE = 2007;
    PARAM_TABLE_INVALID = 2008;
    IN_PROGRESS = 2009;
    DEVICE_BUSY = 2010;

    GATE_RULE_PARSE = 3001;
    GATE_RULE_VIOLATION = 3002;
    GATE_RULES_READ_ONLY = 3003;
    GATE_SEAL_MISMATCH = 3004;
    GATE_LOOSEN = 3005;

    STORE_WRITE_FAILED = 4001;
    STORE_PRIMARY_CORRUPT = 4002;
    STORE_BOTH_CORRUPT = 4003;
    STORE_SCHEMA_TOO_NEW = 4004;
    STORE_MIGRATION_FAILED = 4005;
    STORE_ARCHIVE_FAILED = 4006;

    TOKEN_INVALID = 5001;
    ORIGIN_REJECTED = 5002;
    BIND_FAILED = 5003;
    PORT_OPEN_FAILED = 5004;
    PORT_LOST = 5005;
    HEARTBEAT_TIMEOUT = 5006;
    ALREADY_RUNNING = 5007;
    PORT_WRITE_FAILED = 5008;
    NOT_CONNECTED = 5009;
    CONNECT_TIMEOUT = 5010;

    SELFTEST_FAILED = 6001;
    CLI_FAILED = 6002;
    DEBUG_LOG_UNAVAILABLE = 6003;
    INJECTION_REJECTED = 6004;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn table_is_sorted_unique_and_in_range() {
        let mut seen = HashSet::new();
        let mut prev = 0u16;
        for d in ERROR_TABLE {
            assert!(d.code > prev, "codes must be strictly ascending: {} after {}", d.code, prev);
            prev = d.code;
            assert!(seen.insert(d.code), "duplicate code {}", d.code);
            assert!(Layer::from_code(d.code).is_some(), "code {} outside 1xxx-6xxx", d.code);
            assert_eq!(d.layer, Layer::from_code(d.code).unwrap(), "layer mismatch for {}", d.code);
            assert!(!d.meaning.is_empty() && !d.action.is_empty(), "code {} lacks text", d.code);
        }
    }

    #[test]
    fn every_layer_and_severity_is_used() {
        for layer in [Layer::Compat, Layer::Validate, Layer::Gate, Layer::Store, Layer::Comm, Layer::Debug] {
            assert!(ERROR_TABLE.iter().any(|d| d.layer == layer), "{layer:?} has no codes");
        }
        for sev in [Severity::Info, Severity::Warn, Severity::Error, Severity::Fatal] {
            assert!(ERROR_TABLE.iter().any(|d| d.severity == sev), "{sev:?} has no codes");
        }
    }

    #[test]
    fn named_codes_lookup() {
        assert_eq!(lookup(FRAME_BAD_CRC).unwrap().layer, Layer::Compat);
        assert_eq!(lookup(STATE_NOT_ALLOWED).unwrap().layer, Layer::Validate);
        assert_eq!(lookup(TOKEN_INVALID).unwrap().layer, Layer::Comm);
        assert!(AppError::new(2002).to_string().starts_with("2002 "));
    }
}