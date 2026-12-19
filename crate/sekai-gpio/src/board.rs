//! 板卡/模块级描述：芯片引脚表之上的板级身份、外设占用与引脚覆盖。
//!
//! [`ChipFamily`] / [`FamilySpec`] 描述**硅片**引脚表与能力；[BoardProfile]
//! 描述**具体板卡或模块**：板卡身份、封装、启动器、板级外设占用（reserved /
//! advisory）以及面向具体封装的引脚覆盖（overlay）。解析引脚时始终在基础
//! [FamilySpec] 上叠加本 profile，不复制裁剪整张引脚表。

use alloc::vec::Vec;

use crate::family::{ChipFamily, FamilySpec, FamilySummary, PinCaps, PinFlags, PinSpec};
use crate::pin::{PinId, format_pin_ranges};
use crate::port::GpioError;

/// 板级外设占用引脚的策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeripheralPolicy {
    /// 占用引脚作为普通 GPIO：生效表标记 `reserved`，配置/读写拒绝。
    Reserved,
    /// 声明占用但允许使用：`gpio.check` 给出 warning，其他操作不阻止。
    Advisory,
}

/// 板级外设声明。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoardPeripheral {
    /// 唯一、非空名称，例如 `onboard-led`。
    pub name: &'static str,
    /// 占用/涉及的引脚；非空。
    pub pins: &'static [PinId],
    /// 占用策略。
    pub policy: PeripheralPolicy,
}

/// 单个引脚的板级覆盖（overlay）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PinOverride {
    /// 目标引脚。
    pub pin: PinId,
    /// `false` 表示该封装/板卡未引出该引脚，解析为 `UnknownPin`。
    pub present: bool,
    /// `Some` 覆盖基础 `caps`（`None` 继承）。
    pub caps: Option<PinCaps>,
    /// `Some` 覆盖基础 `flags`（`None` 继承）。
    pub flags: Option<PinFlags>,
    /// `Some` 覆盖基础 `note`（`None` 继承）。
    pub note: Option<&'static str>,
}

/// 板卡/模块级描述。
#[derive(Debug)]
pub struct BoardProfile {
    /// 小写 slug：`a-z0-9-`。
    pub id: &'static str,
    /// 可读名称。
    pub name: &'static str,
    /// 所属芯片家族。
    pub chip: ChipFamily,
    /// 封装名；可为空，例如 `generic` / `LQFP48` / `LQFP100`。
    pub package: &'static str,
    /// 启动器名；可为空，例如 `esptool` / `stm32-rom`。
    pub bootloader: &'static str,
    /// 板级外设占用声明。
    pub peripherals: &'static [BoardPeripheral],
    /// 引脚覆盖列表。
    pub pin_overrides: &'static [PinOverride],
}

impl BoardProfile {
    /// 解析用户输入的引脚名并在本板卡上解析生效表项。
    ///
    /// 先由基础表完成命名解析与家族归属/语法错误分类，再叠加板级覆盖。
    pub fn resolve_in(&self, base: &FamilySpec, text: &str) -> Result<PinSpec, GpioError> {
        let base_pin = base.resolve(text)?;
        self.resolve_id_in(base, base_pin.id)
    }

    /// 按引脚标识解析本板卡上的生效表项。
    ///
    /// 规则：基础表不存在 → `UnknownPin`；`present=false` → `UnknownPin`；
    /// 覆盖 `caps/flags/note`；`Reserved` 外设设置 `reserved` 标志并在
    /// note 为空时填入外设名；其余风险标志原样保留。
    pub fn resolve_id_in(&self, base: &FamilySpec, id: PinId) -> Result<PinSpec, GpioError> {
        let Some(base_pin) = base.by_id(id) else {
            return Err(GpioError::unknown_pin(id));
        };
        let mut effective = *base_pin;
        if let Some(over) = self.pin_overrides.iter().find(|over| over.pin == id) {
            if !over.present {
                return Err(GpioError::unknown_pin(id));
            }
            if let Some(caps) = over.caps {
                effective.caps = caps;
            }
            if let Some(flags) = over.flags {
                effective.flags = flags;
            }
            if let Some(note) = over.note {
                effective.note = note;
            }
        }
        for peripheral in self.peripherals {
            if peripheral.policy == PeripheralPolicy::Reserved && peripheral.pins.contains(&id) {
                effective.flags.reserved = true;
                if effective.note.trim().is_empty() {
                    effective.note = peripheral.name;
                }
            }
        }
        Ok(effective)
    }

    /// 包含该引脚的 `Advisory` 外设名称（去重、按声明顺序）。
    pub fn warnings_for(&self, id: PinId) -> Vec<&'static str> {
        let mut names = Vec::new();
        for peripheral in self.peripherals {
            if peripheral.policy == PeripheralPolicy::Advisory
                && peripheral.pins.contains(&id)
                && !names.contains(&peripheral.name)
            {
                names.push(peripheral.name);
            }
        }
        names
    }

    /// 板卡生效后的家族摘要：跳过隐藏引脚并计入板级覆盖/保留外设。
    pub fn summary_for(&self, base: &FamilySpec) -> FamilySummary {
        let mut visible: Vec<PinSpec> = Vec::new();
        for pin in base.pins {
            if let Ok(effective) = self.resolve_id_in(base, pin.id) {
                visible.push(effective);
            }
        }
        let labels = format_pin_ranges(visible.iter().map(|pin| pin.id));
        let reserved = format_pin_ranges(
            visible
                .iter()
                .filter(|pin| pin.flags.reserved)
                .map(|pin| pin.id),
        );
        let input_only = format_pin_ranges(
            visible
                .iter()
                .filter(|pin| pin.flags.input_only)
                .map(|pin| pin.id),
        );
        FamilySummary {
            pins: visible.len(),
            ports: base.ports,
            labels,
            reserved,
            input_only,
        }
    }

    /// 校验本板卡描述与基础表是否自洽。
    pub fn validate(&self, base: &FamilySpec) -> crate::check::CheckReport {
        crate::check::validate_board(self, base)
    }
}

/// ESP32 classic 通用默认板卡。
pub static ESP32_GENERIC: BoardProfile = BoardProfile {
    id: "esp32-generic",
    name: "ESP32 classic generic",
    chip: ChipFamily::Esp32,
    package: "generic",
    bootloader: "esptool",
    peripherals: &[],
    pin_overrides: &[],
};

/// STM32F103C8 Blue Pill 默认板卡。
pub static STM32F1_BLUE_PILL: BoardProfile = BoardProfile {
    id: "stm32f103c8-blue-pill",
    name: "STM32F103C8 Blue Pill",
    chip: ChipFamily::Stm32F1,
    package: "LQFP48",
    bootloader: "stm32-rom",
    peripherals: &[],
    pin_overrides: &[],
};

/// STM32F407VG LQFP100 默认板卡。
pub static STM32F4_LQFP100: BoardProfile = BoardProfile {
    id: "stm32f407vg-lqfp100",
    name: "STM32F407VG LQFP100",
    chip: ChipFamily::Stm32F4,
    package: "LQFP100",
    bootloader: "stm32-rom",
    peripherals: &[],
    pin_overrides: &[],
};

/// 内置默认板卡：与三个芯片家族表一一对应。
pub fn default_board(chip: ChipFamily) -> &'static BoardProfile {
    match chip {
        ChipFamily::Esp32 => &ESP32_GENERIC,
        ChipFamily::Stm32F1 => &STM32F1_BLUE_PILL,
        ChipFamily::Stm32F4 => &STM32F4_LQFP100,
    }
}

/// 按板卡 id 查找内置 profile；不在内置表中返回 `None`。
pub fn find(id: &str) -> Option<&'static BoardProfile> {
    match id {
        "esp32-generic" => Some(&ESP32_GENERIC),
        "stm32f103c8-blue-pill" => Some(&STM32F1_BLUE_PILL),
        "stm32f407vg-lqfp100" => Some(&STM32F4_LQFP100),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BoardPeripheral, BoardProfile, ESP32_GENERIC, PeripheralPolicy, PinOverride,
        STM32F1_BLUE_PILL, STM32F4_LQFP100, default_board, find,
    };
    use crate::family::{ChipFamily, PinCaps, PinFlags};
    use crate::pin::{PinId, Port};
    use crate::port::GpioError;

    #[test]
    fn defaults_align_with_family_tables() {
        for family in [ChipFamily::Esp32, ChipFamily::Stm32F1, ChipFamily::Stm32F4] {
            let board = default_board(family);
            assert_eq!(board.chip, family);
            assert_eq!(find(board.id).map(|found| found.id), Some(board.id));
            assert_eq!(board.validate(family.spec()).issues.len(), 0);
            let summary = board.summary_for(family.spec());
            let base = family.spec().summary();
            assert_eq!(summary.pins, base.pins);
            assert_eq!(summary.labels, base.labels);
            assert_eq!(summary.reserved, base.reserved);
            assert_eq!(summary.input_only, base.input_only);
            assert_eq!(summary.ports, base.ports);
        }
        assert_eq!(ESP32_GENERIC.id, "esp32-generic");
        assert_eq!(STM32F1_BLUE_PILL.id, "stm32f103c8-blue-pill");
        assert_eq!(STM32F4_LQFP100.id, "stm32f407vg-lqfp100");
        assert!(find("missing").is_none());
    }

    static OVERRIDE_PINS: &[PinOverride] = &[
        PinOverride {
            pin: PinId::io(4),
            present: true,
            caps: Some(PinCaps::INPUT_ONLY),
            flags: None,
            note: Some("板级输入脚"),
        },
        PinOverride {
            pin: PinId::io(5),
            present: false,
            caps: None,
            flags: None,
            note: None,
        },
    ];

    static PERIPHERALS: &[BoardPeripheral] = &[
        BoardPeripheral {
            name: "onboard-led",
            pins: &[PinId::io(2)],
            policy: PeripheralPolicy::Reserved,
        },
        BoardPeripheral {
            name: "shared-bus",
            pins: &[PinId::io(4)],
            policy: PeripheralPolicy::Advisory,
        },
    ];

    static CUSTOM: BoardProfile = BoardProfile {
        id: "esp32-custom",
        name: "ESP32 custom",
        chip: ChipFamily::Esp32,
        package: "WROOM",
        bootloader: "esptool",
        peripherals: PERIPHERALS,
        pin_overrides: OVERRIDE_PINS,
    };

    #[test]
    fn overlay_reserves_hides_and_advises() {
        let base = ChipFamily::Esp32.spec();
        let custom = &CUSTOM;
        assert_eq!(custom.validate(base).issues.len(), 0);

        let io4 = custom.resolve_id_in(base, PinId::io(4)).unwrap();
        assert_eq!(io4.caps, PinCaps::INPUT_ONLY);
        assert_eq!(io4.note, "板级输入脚");

        assert!(matches!(
            custom.resolve_id_in(base, PinId::io(5)),
            Err(GpioError::UnknownPin(_))
        ));
        assert!(matches!(
            custom.resolve_in(base, "IO5"),
            Err(GpioError::UnknownPin(_))
        ));

        let io2 = custom.resolve_id_in(base, PinId::io(2)).unwrap();
        assert!(io2.flags.reserved);
        assert!(io2.flags.strap, "基础风险标志仍保留");
        assert_eq!(io2.note, "onboard-led");

        assert_eq!(custom.warnings_for(PinId::io(4)), alloc::vec!["shared-bus"]);
        assert!(custom.warnings_for(PinId::io(3)).is_empty());

        let summary = custom.summary_for(base);
        assert_eq!(summary.pins, base.pin_count() - 1);
        assert!(summary.labels.contains("IO2"));
        assert!(summary.reserved.contains("IO2"));
        assert!(!summary.labels.contains("IO5"));

        // 解析不修改基础表。
        assert_eq!(
            base.by_id(PinId::io(4)).unwrap().caps,
            PinCaps::ALL,
            "基础表必须保持不可变"
        );
        assert_eq!(base.resolve("IO5").unwrap().id, PinId::io(5));
        let _ = Port::A;
        let _ = PinFlags::NONE;
    }
}
