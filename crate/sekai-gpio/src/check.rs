//! 统一的家族/板级/端口诊断与校验。
//!
//! 所有校验都是确定性、只读、无副作用的：供 `gpio.check` 做板级诊断，也
//! 用于测试与预检；不会修改端口状态或硬件寄存器。

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::board::BoardProfile;
use crate::family::{FamilyKind, FamilySpec, PinFlags};
use crate::pin::PinId;
use crate::port::GpioPort;

/// 诊断级别。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    /// 错误：描述/配置自洽性被破坏。
    Error,
    /// 警告：合法但值得注意（例如板级覆盖清除保护标志）。
    Warning,
}

impl Severity {
    /// 工具输出使用的文本。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
        }
    }
}

/// 单条诊断。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    /// 级别。
    pub severity: Severity,
    /// 稳定诊断码（snake_case）。
    pub code: &'static str,
    /// 可读说明。
    pub message: String,
}

/// 一次校验的诊断集合。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CheckReport {
    /// 诊断列表（按校验顺序）。
    pub issues: Vec<Diagnostic>,
}

impl CheckReport {
    /// 空报告。
    pub fn new() -> Self {
        Self::default()
    }

    /// 追加一条 error。
    pub fn error(&mut self, code: &'static str, message: impl Into<String>) {
        self.issues.push(Diagnostic {
            severity: Severity::Error,
            code,
            message: message.into(),
        });
    }

    /// 追加一条 warning。
    pub fn warning(&mut self, code: &'static str, message: impl Into<String>) {
        self.issues.push(Diagnostic {
            severity: Severity::Warning,
            code,
            message: message.into(),
        });
    }

    /// 遍历所有 error。
    pub fn errors(&self) -> impl Iterator<Item = &Diagnostic> {
        self.issues
            .iter()
            .filter(|issue| issue.severity == Severity::Error)
    }

    /// 遍历所有 warning。
    pub fn warnings(&self) -> impl Iterator<Item = &Diagnostic> {
        self.issues
            .iter()
            .filter(|issue| issue.severity == Severity::Warning)
    }

    /// 合并另一份报告（按顺序追加）。
    pub fn extend(&mut self, other: CheckReport) {
        self.issues.extend(other.issues);
    }

    /// 是否没有 error（warning 不影响 ok）。
    pub fn is_ok(&self) -> bool {
        self.errors().next().is_none()
    }
}

/// 校验一个家族引脚表自身是否自洽。
pub fn validate_family(spec: &FamilySpec) -> CheckReport {
    let mut report = CheckReport::new();
    if spec.slots == 0 {
        report.error("family_slot_out_of_range", "家族表 slots 必须大于 0");
    }

    let mut seen_ports: Vec<crate::pin::Port> = Vec::new();
    for &port in spec.ports {
        if seen_ports.contains(&port) {
            report.error("family_duplicate_port", format!("端口 {port} 重复声明"));
        } else {
            seen_ports.push(port);
        }
    }

    let mut seen_ids: Vec<PinId> = Vec::new();
    let mut seen_slots: Vec<u16> = Vec::new();
    let mut previous_slot: Option<u16> = None;
    for pin in spec.pins {
        if usize::from(pin.slot) >= spec.slots {
            report.error(
                "family_slot_out_of_range",
                format!(
                    "引脚 {} 槽位 {} 越界（slots={}）",
                    pin.id, pin.slot, spec.slots
                ),
            );
        }
        if seen_ids.contains(&pin.id) {
            report.error("family_duplicate_pin", format!("引脚 {} 重复声明", pin.id));
        } else {
            seen_ids.push(pin.id);
        }
        if seen_slots.contains(&pin.slot) {
            report.error(
                "family_duplicate_slot",
                format!("槽位 {} 重复声明（引脚 {}）", pin.slot, pin.id),
            );
        } else {
            seen_slots.push(pin.slot);
        }
        if let Some(previous) = previous_slot
            && pin.slot < previous
        {
            report.error(
                "family_unsorted_slots",
                format!(
                    "引脚 {} 槽位 {} 小于前一项槽位 {}",
                    pin.id, pin.slot, previous
                ),
            );
        }
        previous_slot = Some(pin.slot);

        match (spec.family, pin.id) {
            (FamilyKind::Esp32, PinId::Io(_)) => {}
            (FamilyKind::Stm32, PinId::Port { port, .. }) => {
                if !spec.ports.contains(&port) {
                    report.error(
                        "family_port_not_listed",
                        format!("引脚 {} 的端口 {} 不在家族 ports 列表", pin.id, port),
                    );
                }
            }
            _ => {
                report.error(
                    "family_pin_family_mismatch",
                    format!("引脚 {} 与家族 {} 不匹配", pin.id, spec.family.as_str()),
                );
            }
        }
    }
    report
}

fn valid_board_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

fn is_hidden(board: &BoardProfile, pin: PinId) -> bool {
    board
        .pin_overrides
        .iter()
        .any(|over| over.pin == pin && !over.present)
}

fn protective_flags_cleared(base: PinFlags, over: PinFlags) -> Vec<&'static str> {
    let mut cleared = Vec::new();
    if base.strap && !over.strap {
        cleared.push("strap");
    }
    if base.uart0 && !over.uart0 {
        cleared.push("uart0");
    }
    if base.psram && !over.psram {
        cleared.push("psram");
    }
    if base.swd && !over.swd {
        cleared.push("swd");
    }
    if base.jtag && !over.jtag {
        cleared.push("jtag");
    }
    if base.osc && !over.osc {
        cleared.push("osc");
    }
    if base.boot && !over.boot {
        cleared.push("boot");
    }
    cleared
}

/// 校验一个板级 profile 与基础表是否自洽。
pub fn validate_board(board: &BoardProfile, base: &FamilySpec) -> CheckReport {
    let mut report = CheckReport::new();
    if !valid_board_id(board.id) {
        report.error(
            "board_id_invalid",
            format!("板卡 id '{}' 非法：必须是非空 a-z0-9- slug", board.id),
        );
    }
    if board.name.trim().is_empty() {
        report.error("board_name_empty", "板卡 name 不能为空");
    }
    if board.chip.chip() != base.chip || board.chip.kind() != base.family {
        report.error(
            "board_chip_mismatch",
            format!(
                "板卡 {} 的芯片 {} 与基础表 {}（{:?}）不一致",
                board.id,
                board.chip.chip(),
                base.chip,
                base.family
            ),
        );
    }

    let mut seen_overrides: Vec<PinId> = Vec::new();
    for over in board.pin_overrides {
        let base_pin = base.by_id(over.pin);
        if base_pin.is_none() {
            report.error(
                "board_override_unknown_pin",
                format!("板卡 {} 覆盖了基础表不存在的引脚 {}", board.id, over.pin),
            );
        }
        if seen_overrides.contains(&over.pin) {
            report.error(
                "board_override_duplicate_pin",
                format!("板卡 {} 对引脚 {} 重复覆盖", board.id, over.pin),
            );
        } else {
            seen_overrides.push(over.pin);
        }
        if !over.present && (over.caps.is_some() || over.flags.is_some() || over.note.is_some()) {
            report.error(
                "board_override_absent_conflict",
                format!(
                    "引脚 {} 标记为未引出，却同时设置了 caps/flags/note",
                    over.pin
                ),
            );
        }
        if let Some(base_pin) = base_pin
            && over.present
            && let Some(flags) = over.flags
        {
            if base_pin.flags.reserved && !flags.reserved {
                report.warning(
                    "board_reserved_cleared",
                    format!("引脚 {} 的板级覆盖清除了基础 reserved 标志", over.pin),
                );
            }
            let cleared = protective_flags_cleared(base_pin.flags, flags);
            if !cleared.is_empty() {
                let mut names = String::new();
                for (index, name) in cleared.iter().enumerate() {
                    if index > 0 {
                        names.push(',');
                    }
                    names.push_str(name);
                }
                report.warning(
                    "board_protective_flag_cleared",
                    format!("引脚 {} 的板级覆盖清除了保护/风险标志：{}", over.pin, names),
                );
            }
        }
    }

    let mut seen_names: Vec<&'static str> = Vec::new();
    let mut declared_pins: Vec<(PinId, &'static str)> = Vec::new();
    let mut warned_shared: Vec<PinId> = Vec::new();
    for peripheral in board.peripherals {
        if peripheral.name.trim().is_empty() {
            report.error(
                "board_peripheral_name_empty",
                format!("板卡 {} 存在空名称外设", board.id),
            );
        }
        if seen_names.contains(&peripheral.name) {
            report.error(
                "board_peripheral_duplicate_name",
                format!("板卡 {} 外设名称 {} 重复", board.id, peripheral.name),
            );
        } else {
            seen_names.push(peripheral.name);
        }
        if peripheral.pins.is_empty() {
            report.error(
                "board_peripheral_empty_pins",
                format!("外设 {} 未声明任何引脚", peripheral.name),
            );
        }
        let mut seen_in_peripheral: Vec<PinId> = Vec::new();
        for &pin in peripheral.pins {
            if seen_in_peripheral.contains(&pin) {
                report.error(
                    "board_peripheral_duplicate_pin",
                    format!("外设 {} 重复声明引脚 {}", peripheral.name, pin),
                );
            } else {
                seen_in_peripheral.push(pin);
            }
            if base.by_id(pin).is_none() || is_hidden(board, pin) {
                report.error(
                    "board_peripheral_unknown_pin",
                    format!(
                        "外设 {} 声明的引脚 {} 不存在或在该板卡上未引出",
                        peripheral.name, pin
                    ),
                );
            }
            if let Some((_, owner)) = declared_pins
                .iter()
                .find(|(declared, owner)| *declared == pin && *owner != peripheral.name)
            {
                if !warned_shared.contains(&pin) {
                    warned_shared.push(pin);
                    report.warning(
                        "board_peripheral_shared_pin",
                        format!(
                            "引脚 {} 被多个外设声明（{} / {}）",
                            pin, owner, peripheral.name
                        ),
                    );
                }
            } else if !declared_pins.iter().any(|(declared, _)| *declared == pin) {
                declared_pins.push((pin, peripheral.name));
            }
        }
    }
    report
}

/// 校验一个端口实例：合并家族表、板级 profile，并检查后端身份一致性。
pub fn validate_port<P: GpioPort>(port: &P) -> CheckReport {
    let spec = port.spec();
    let board = port.board();
    let mut report = validate_family(spec);
    report.extend(validate_board(board, spec));
    let mismatch = board.chip.chip() != spec.chip
        || board.chip.kind() != spec.family
        || !core::ptr::eq(board.chip.spec(), spec);
    if mismatch {
        report.error(
            "profile_chip_mismatch",
            format!(
                "端口后端 spec（{} / {:?}）与板级 profile {} 的芯片（{}）不一致",
                spec.chip,
                spec.family,
                board.id,
                board.chip.chip()
            ),
        );
    }
    report
}

#[cfg(test)]
mod tests {
    use super::{CheckReport, Severity, validate_board, validate_family};
    use crate::board::{BoardPeripheral, BoardProfile, PeripheralPolicy, PinOverride};
    use crate::family::{ChipFamily, FamilyKind, FamilySpec, PinCaps, PinFlags, PinSpec};
    use crate::pin::{PinId, Port};
    use alloc::boxed::Box;

    fn pin(id: PinId, slot: u16) -> PinSpec {
        PinSpec {
            id,
            slot,
            caps: PinCaps::ALL,
            flags: PinFlags::NONE,
            note: "",
        }
    }

    fn has_code(report: &CheckReport, code: &str) -> bool {
        report.issues.iter().any(|issue| issue.code == code)
    }

    #[test]
    fn default_family_and_board_tables_are_clean() {
        for family in [ChipFamily::Esp32, ChipFamily::Stm32F1, ChipFamily::Stm32F4] {
            let spec = family.spec();
            let family_report = validate_family(spec);
            assert!(
                family_report.issues.is_empty(),
                "{family} 家族表诊断：{:?}",
                family_report.issues
            );
            let board = crate::board::default_board(family);
            let board_report = validate_board(board, spec);
            assert!(
                board_report.issues.is_empty(),
                "{family} 默认板卡诊断：{:?}",
                board_report.issues
            );
        }
    }

    #[test]
    fn bad_family_tables_report_expected_codes() {
        let pins: &'static [PinSpec] = Box::leak(Box::new([
            pin(PinId::io(1), 5),
            pin(PinId::io(1), 2),
            pin(PinId::port(Port::A, 1), 5),
        ]));
        let spec = FamilySpec {
            family: FamilyKind::Esp32,
            chip: "bad",
            pins,
            slots: 4,
            ports: &[Port::A, Port::A],
        };
        let report = validate_family(&spec);
        assert!(has_code(&report, "family_slot_out_of_range"));
        assert!(has_code(&report, "family_duplicate_pin"));
        assert!(has_code(&report, "family_duplicate_slot"));
        assert!(has_code(&report, "family_unsorted_slots"));
        assert!(has_code(&report, "family_pin_family_mismatch"));
        assert!(has_code(&report, "family_duplicate_port"));
        assert!(
            report
                .errors()
                .all(|issue| issue.severity == Severity::Error)
        );

        let stm_pins: &'static [PinSpec] = Box::leak(Box::new([pin(PinId::port(Port::D, 0), 0)]));
        let stm = FamilySpec {
            family: FamilyKind::Stm32,
            chip: "stm32f1",
            pins: stm_pins,
            slots: 1,
            ports: &[Port::A],
        };
        assert!(has_code(&validate_family(&stm), "family_port_not_listed"));
    }

    const BASE_PINS: &[PinSpec] = &[
        PinSpec {
            id: PinId::io(0),
            slot: 0,
            caps: PinCaps::ALL,
            flags: PinFlags::NONE.with_reserved(),
            note: "",
        },
        PinSpec {
            id: PinId::io(1),
            slot: 1,
            caps: PinCaps::ALL,
            flags: PinFlags::NONE.with_strap(),
            note: "",
        },
        PinSpec {
            id: PinId::io(2),
            slot: 2,
            caps: PinCaps::ALL,
            flags: PinFlags::NONE,
            note: "",
        },
    ];

    static BASE: FamilySpec = FamilySpec {
        family: FamilyKind::Esp32,
        chip: "esp32",
        pins: BASE_PINS,
        slots: 4,
        ports: &[],
    };

    #[test]
    fn bad_board_profiles_report_expected_codes() {
        static OVERRIDES: &[PinOverride] = &[
            PinOverride {
                pin: PinId::io(2),
                present: true,
                caps: Some(PinCaps::ALL),
                flags: Some(PinFlags::NONE),
                note: None,
            },
            PinOverride {
                pin: PinId::io(2),
                present: false,
                caps: Some(PinCaps::ALL),
                flags: None,
                note: None,
            },
            PinOverride {
                pin: PinId::io(9),
                present: true,
                caps: None,
                flags: None,
                note: None,
            },
            PinOverride {
                pin: PinId::io(0),
                present: true,
                caps: None,
                flags: Some(PinFlags::NONE),
                note: None,
            },
            PinOverride {
                pin: PinId::io(1),
                present: true,
                caps: None,
                flags: Some(PinFlags::NONE),
                note: None,
            },
        ];
        static PERIPHERALS: &[BoardPeripheral] = &[
            BoardPeripheral {
                name: "",
                pins: &[],
                policy: PeripheralPolicy::Advisory,
            },
            BoardPeripheral {
                name: "dup",
                pins: &[PinId::io(2), PinId::io(2), PinId::io(3)],
                policy: PeripheralPolicy::Reserved,
            },
            BoardPeripheral {
                name: "dup",
                pins: &[PinId::io(2)],
                policy: PeripheralPolicy::Advisory,
            },
            BoardPeripheral {
                name: "other",
                pins: &[PinId::io(2)],
                policy: PeripheralPolicy::Advisory,
            },
        ];
        let board = BoardProfile {
            id: "Bad_ID",
            name: " ",
            chip: ChipFamily::Stm32F1,
            package: "",
            bootloader: "",
            peripherals: PERIPHERALS,
            pin_overrides: OVERRIDES,
        };
        let report = validate_board(&board, &BASE);
        for code in [
            "board_id_invalid",
            "board_name_empty",
            "board_chip_mismatch",
            "board_override_unknown_pin",
            "board_override_duplicate_pin",
            "board_override_absent_conflict",
            "board_reserved_cleared",
            "board_protective_flag_cleared",
            "board_peripheral_name_empty",
            "board_peripheral_empty_pins",
            "board_peripheral_duplicate_name",
            "board_peripheral_duplicate_pin",
            "board_peripheral_unknown_pin",
            "board_peripheral_shared_pin",
        ] {
            assert!(
                has_code(&report, code),
                "缺少诊断 {code}：{:?}",
                report.issues
            );
        }
    }

    #[test]
    fn default_boards_are_ok_and_port_mismatch_is_reported() {
        use crate::config::{Level, PinConfig};
        use crate::port::{GpioError, GpioPort, PinDescription};
        use crate::virtual_gpio::VirtualGpio;

        let port = VirtualGpio::new(ChipFamily::Esp32);
        let report = crate::check::validate_port(&port);
        assert!(report.issues.is_empty(), "{:?}", report.issues);

        struct MismatchPort;
        impl GpioPort for MismatchPort {
            fn spec(&self) -> &'static FamilySpec {
                ChipFamily::Esp32.spec()
            }
            fn board(&self) -> &'static BoardProfile {
                &crate::board::STM32F1_BLUE_PILL
            }
            fn configure(&mut self, _: PinId, _: PinConfig) -> Result<(), GpioError> {
                Ok(())
            }
            fn read(&mut self, _: PinId) -> Result<Level, GpioError> {
                Ok(Level::Low)
            }
            fn write(&mut self, _: PinId, _: Level) -> Result<(), GpioError> {
                Ok(())
            }
            fn describe(&mut self, _: PinId) -> Result<PinDescription, GpioError> {
                Err(GpioError::invalid("unused"))
            }
        }
        let report = crate::check::validate_port(&MismatchPort);
        assert!(has_code(&report, "board_chip_mismatch"));
        assert!(has_code(&report, "profile_chip_mismatch"));
        assert!(!report.is_ok());
    }
}
