//! UART session and board GPIO policy shared by the firmware and host simulations.
#![no_std]

extern crate alloc;

use alloc::rc::Rc;
use core::{cell::RefCell, fmt};
use sekai::direct::ToolHost;
use sekai::direct::uart::{Kind, Packet, SESSION_TIMEOUT_MS};
use sekai::sekai_clock::Clock;
use sekai::sekai_tool::{RegistryError, ToolRegistry};
use sekai_gpio::ChipFamily;
use sekai_gpio::board::{self, BoardProfile, PinOverride};
use sekai_gpio::config::{Direction, Level, PinConfig, Pull, ensure_not_reserved, validate_config};
use sekai_gpio::family::{FamilyKind, FamilySpec, PinCaps, PinFlags, PinSpec};
use sekai_gpio::pin::{PinId, Port};
use sekai_gpio::port::{BackendKind, GpioError, GpioPort, PinDescription};
use sekai_gpio::tools::register_tools;

pub const LOOPBACK_OUT: PinId = PinId::port(Port::B, 0);
pub const LOOPBACK_IN: PinId = PinId::port(Port::B, 1);

const PINS: &[PinSpec] = &[
    PinSpec {
        id: LOOPBACK_OUT,
        slot: 16,
        caps: PinCaps::ALL,
        flags: PinFlags::NONE,
        note: "loopback output",
    },
    PinSpec {
        id: LOOPBACK_IN,
        slot: 17,
        caps: PinCaps::ALL,
        flags: PinFlags::NONE,
        note: "loopback input",
    },
];

macro_rules! hidden {
    ($port:ident, $pin:literal) => {
        PinOverride {
            pin: PinId::port(Port::$port, $pin),
            present: false,
            caps: None,
            flags: None,
            note: None,
        }
    };
}

macro_rules! loopback {
    ($port:ident, $pin:literal, $note:literal) => {
        PinOverride {
            pin: PinId::port(Port::$port, $pin),
            present: true,
            caps: Some(PinCaps::ALL),
            flags: Some(PinFlags::NONE),
            note: Some($note),
        }
    };
}

static BLUE_PILL_OVERRIDES: &[PinOverride] = &[
    hidden!(A, 0),
    hidden!(A, 1),
    hidden!(A, 2),
    hidden!(A, 3),
    hidden!(A, 4),
    hidden!(A, 5),
    hidden!(A, 6),
    hidden!(A, 7),
    hidden!(A, 8),
    hidden!(A, 9),
    hidden!(A, 10),
    hidden!(A, 11),
    hidden!(A, 12),
    hidden!(A, 13),
    hidden!(A, 14),
    hidden!(A, 15),
    hidden!(B, 2),
    hidden!(B, 3),
    hidden!(B, 4),
    hidden!(B, 5),
    hidden!(B, 6),
    hidden!(B, 7),
    hidden!(B, 8),
    hidden!(B, 9),
    hidden!(B, 10),
    hidden!(B, 11),
    hidden!(B, 12),
    hidden!(B, 13),
    hidden!(B, 14),
    hidden!(B, 15),
    hidden!(C, 13),
    hidden!(C, 14),
    hidden!(C, 15),
    loopback!(B, 0, "loopback output"),
    loopback!(B, 1, "loopback input"),
];

static DISCOVERY_OVERRIDES: &[PinOverride] = &[
    hidden!(A, 0),
    hidden!(A, 1),
    hidden!(A, 2),
    hidden!(A, 3),
    hidden!(A, 4),
    hidden!(A, 5),
    hidden!(A, 6),
    hidden!(A, 7),
    hidden!(A, 8),
    hidden!(A, 9),
    hidden!(A, 10),
    hidden!(A, 11),
    hidden!(A, 12),
    hidden!(A, 13),
    hidden!(A, 14),
    hidden!(A, 15),
    hidden!(B, 2),
    hidden!(B, 3),
    hidden!(B, 4),
    hidden!(B, 5),
    hidden!(B, 6),
    hidden!(B, 7),
    hidden!(B, 8),
    hidden!(B, 9),
    hidden!(B, 10),
    hidden!(B, 11),
    hidden!(B, 12),
    hidden!(B, 13),
    hidden!(B, 14),
    hidden!(B, 15),
    hidden!(C, 0),
    hidden!(C, 1),
    hidden!(C, 2),
    hidden!(C, 3),
    hidden!(C, 4),
    hidden!(C, 5),
    hidden!(C, 6),
    hidden!(C, 7),
    hidden!(C, 8),
    hidden!(C, 9),
    hidden!(C, 10),
    hidden!(C, 11),
    hidden!(C, 12),
    hidden!(C, 13),
    hidden!(C, 14),
    hidden!(C, 15),
    hidden!(D, 0),
    hidden!(D, 1),
    hidden!(D, 2),
    hidden!(D, 3),
    hidden!(D, 4),
    hidden!(D, 5),
    hidden!(D, 6),
    hidden!(D, 7),
    hidden!(D, 8),
    hidden!(D, 9),
    hidden!(D, 10),
    hidden!(D, 11),
    hidden!(D, 12),
    hidden!(D, 13),
    hidden!(D, 14),
    hidden!(D, 15),
    hidden!(E, 0),
    hidden!(E, 1),
    hidden!(E, 2),
    hidden!(E, 3),
    hidden!(E, 4),
    hidden!(E, 5),
    hidden!(E, 6),
    hidden!(E, 7),
    hidden!(E, 8),
    hidden!(E, 9),
    hidden!(E, 10),
    hidden!(E, 11),
    hidden!(E, 12),
    hidden!(E, 13),
    hidden!(E, 14),
    hidden!(E, 15),
    loopback!(B, 0, "loopback output"),
    loopback!(B, 1, "loopback input"),
];

pub static BLUE_PILL: FamilySpec = FamilySpec {
    family: FamilyKind::Stm32,
    chip: "stm32f1",
    pins: PINS,
    slots: 32,
    ports: &[Port::B],
};

pub static DISCOVERY: FamilySpec = FamilySpec {
    chip: "stm32f4",
    ..BLUE_PILL
};

/// Blue Pill 板级 profile（仅暴露回环引脚 PB0/PB1；独立 id，不与内置默认板卡冲突）。
pub static BLUE_PILL_BOARD: BoardProfile = BoardProfile {
    id: "stm32f103c8-blue-pill-loopback",
    name: "STM32F103C8 Blue Pill",
    chip: ChipFamily::Stm32F1,
    package: "LQFP48",
    bootloader: "stm32-rom",
    peripherals: &[],
    pin_overrides: BLUE_PILL_OVERRIDES,
};

/// Discovery 板级 profile（仅暴露回环引脚 PB0/PB1）。
pub static DISCOVERY_BOARD: BoardProfile = BoardProfile {
    id: "stm32f407vg-discovery",
    name: "STM32F407VG Discovery",
    chip: ChipFamily::Stm32F4,
    package: "LQFP100",
    bootloader: "stm32-rom",
    peripherals: &[],
    pin_overrides: DISCOVERY_OVERRIDES,
};

fn board_for(spec: &'static FamilySpec) -> &'static BoardProfile {
    if core::ptr::eq(spec, &BLUE_PILL) {
        &BLUE_PILL_BOARD
    } else if core::ptr::eq(spec, &DISCOVERY) {
        &DISCOVERY_BOARD
    } else {
        board::default_board(ChipFamily::Stm32F1)
    }
}

const INPUT: PinConfig = PinConfig {
    direction: Direction::Input,
    level: Level::Low,
    pull: Pull::None,
    open_drain: false,
};

struct BoardGpio<P> {
    port: Rc<RefCell<P>>,
    spec: &'static FamilySpec,
    board: &'static BoardProfile,
}

impl<P> Clone for BoardGpio<P> {
    fn clone(&self) -> Self {
        Self {
            port: Rc::clone(&self.port),
            spec: self.spec,
            board: self.board,
        }
    }
}

impl<P> BoardGpio<P> {
    fn require_pin(&self, pin: PinId) -> Result<PinSpec, GpioError> {
        self.board.resolve_id_in(self.spec, pin)
    }
}

impl<P: GpioPort> GpioPort for BoardGpio<P> {
    fn spec(&self) -> &'static FamilySpec {
        self.spec
    }

    fn board(&self) -> &'static BoardProfile {
        self.board
    }

    fn backend(&self) -> BackendKind {
        self.port.borrow().backend()
    }

    fn configure(&mut self, pin: PinId, config: PinConfig) -> Result<(), GpioError> {
        let spec = self.require_pin(pin)?;
        validate_config(&spec, &config)?;
        self.port.borrow_mut().configure(pin, config)
    }

    fn read(&mut self, pin: PinId) -> Result<Level, GpioError> {
        let spec = self.require_pin(pin)?;
        ensure_not_reserved(&spec)?;
        self.port.borrow_mut().read(pin)
    }

    fn write(&mut self, pin: PinId, level: Level) -> Result<(), GpioError> {
        let spec = self.require_pin(pin)?;
        ensure_not_reserved(&spec)?;
        self.port.borrow_mut().write(pin, level)
    }

    fn describe(&mut self, pin: PinId) -> Result<PinDescription, GpioError> {
        let spec = self.require_pin(pin)?;
        let mut description = self.port.borrow_mut().describe(pin)?;
        description.spec = spec;
        Ok(description)
    }

    fn configured_count(&self) -> usize {
        self.port.borrow().configured_count()
    }
}

#[derive(Debug)]
pub enum Error<E> {
    Gpio(GpioError),
    Registry(RegistryError),

    Transport(E),
}

impl<E: fmt::Debug> fmt::Display for Error<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

pub struct Worker<P, C: Clock + Clone> {
    gpio: BoardGpio<P>,
    clock: C,
    worker_id: &'static str,
    active: Option<Session<C>>,
    retired: [u64; 8],
    next_retired: usize,
}

struct Session<C: Clock> {
    id: u64,
    last_ping: u64,
    host: ToolHost<C>,
}

impl<P: GpioPort + 'static, C: Clock + Clone> Worker<P, C> {
    pub fn new(
        port: P,
        spec: &'static FamilySpec,
        worker_id: &'static str,
        clock: C,
    ) -> Result<Self, GpioError> {
        let board = board_for(spec);
        let mut gpio = BoardGpio {
            port: Rc::new(RefCell::new(port)),
            spec: board.chip.spec(),
            board,
        };
        gpio.configure(LOOPBACK_OUT, INPUT)?;
        gpio.configure(LOOPBACK_IN, INPUT)?;
        Ok(Self {
            gpio,
            clock,
            worker_id,
            active: None,
            retired: [0; 8],
            next_retired: 0,
        })
    }

    pub fn close(&mut self) -> Result<(), GpioError> {
        if let Some(session) = self.active.take() {
            self.retired[self.next_retired] = session.id;
            self.next_retired = (self.next_retired + 1) % self.retired.len();
        }
        self.gpio.configure(LOOPBACK_OUT, INPUT)?;
        self.gpio.configure(LOOPBACK_IN, INPUT)
    }

    pub fn receive<E>(
        &mut self,
        packet: Packet<'_>,
        mut send: impl FnMut(Packet<'_>) -> Result<(), E>,
    ) -> Result<(), Error<E>> {
        let result = self.handle(packet, &mut send);
        if result.is_err() {
            self.close().map_err(Error::Gpio)?;
        }
        result
    }

    fn handle<E>(
        &mut self,
        packet: Packet<'_>,
        send: &mut impl FnMut(Packet<'_>) -> Result<(), E>,
    ) -> Result<(), Error<E>> {
        let now = self.clock.monotonic_ms();
        self.expire(now).map_err(Error::Gpio)?;
        let id = packet.session;
        if packet.kind == Kind::Open
            && !self.retired.contains(&id)
            && self.active.as_ref().map(|s| s.id) != Some(id)
        {
            self.close().map_err(Error::Gpio)?;
            let mut tools = ToolRegistry::new();
            register_tools(&mut tools, self.gpio.clone()).map_err(Error::Registry)?;
            let mut host = ToolHost::new(self.clock.clone(), tools, id);
            let hello = host.hello(self.worker_id, env!("CARGO_PKG_VERSION"));
            send(Packet {
                kind: Kind::Data,
                session: id,
                payload: &hello,
            })
            .map_err(Error::Transport)?;
            self.active = Some(Session {
                id,
                last_ping: now,
                host,
            });
            return send(Packet {
                kind: Kind::Ready,
                session: id,
                payload: &[],
            })
            .map_err(Error::Transport);
        }
        let Some(session) = self.active.as_mut().filter(|active| active.id == id) else {
            return Ok(());
        };
        match packet.kind {
            Kind::Open | Kind::Ping => {
                session.last_ping = now;
                send(Packet {
                    kind: Kind::Pong,
                    session: id,
                    payload: &[],
                })
                .map_err(Error::Transport)
            }
            Kind::Close => self.close().map_err(Error::Gpio),
            Kind::Data => {
                session
                    .host
                    .on_frame(packet.payload, |payload| {
                        send(Packet {
                            kind: Kind::Data,
                            session: id,
                            payload,
                        })
                    })
                    .map_err(Error::Transport)?;
                send(Packet {
                    kind: Kind::Ready,
                    session: id,
                    payload: &[],
                })
                .map_err(Error::Transport)
            }
            Kind::Pong | Kind::Ready => Ok(()),
        }
    }

    pub fn poll(&mut self) -> Result<(), GpioError> {
        self.expire(self.clock.monotonic_ms())
    }

    fn expire(&mut self, now: u64) -> Result<(), GpioError> {
        if self
            .active
            .as_ref()
            .is_some_and(|session| now.saturating_sub(session.last_ping) >= SESSION_TIMEOUT_MS)
        {
            self.close()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::rc::Rc;
    use core::cell::RefCell;
    use sekai_gpio::board::{BoardPeripheral, PeripheralPolicy};
    use sekai_gpio::virtual_gpio::VirtualGpio;

    static RESERVED_PERIPHERALS: &[BoardPeripheral] = &[BoardPeripheral {
        name: "onboard-led",
        pins: &[PinId::port(Port::B, 0)],
        policy: PeripheralPolicy::Reserved,
    }];

    static RESERVED_BOARD: BoardProfile = BoardProfile {
        id: "stm32f1-reserved-test",
        name: "STM32F1 reserved test",
        chip: ChipFamily::Stm32F1,
        package: "LQFP48",
        bootloader: "stm32-rom",
        peripherals: RESERVED_PERIPHERALS,
        pin_overrides: &[],
    };

    fn gpio(port: VirtualGpio, board: &'static BoardProfile) -> BoardGpio<VirtualGpio> {
        BoardGpio {
            port: Rc::new(RefCell::new(port)),
            spec: ChipFamily::Stm32F1.spec(),
            board,
        }
    }

    #[test]
    fn hidden_pin_is_unknown_on_loopback_board() {
        let mut gpio = gpio(VirtualGpio::new(ChipFamily::Stm32F1), &BLUE_PILL_BOARD);
        let hidden = PinId::port(Port::A, 5);
        for error in [
            gpio.configure(hidden, INPUT).unwrap_err(),
            gpio.read(hidden).unwrap_err(),
            gpio.write(hidden, Level::High).unwrap_err(),
            gpio.describe(hidden).unwrap_err(),
        ] {
            assert!(matches!(error, GpioError::UnknownPin(_)), "{error:?}");
            assert!(error.message().contains("不存在"), "{}", error.message());
        }
        let visible = gpio.describe(LOOPBACK_OUT).unwrap();
        assert_eq!(visible.spec.note, "loopback output");
    }

    #[test]
    fn reserved_peripheral_is_rejected_before_backend() {
        let mut gpio = gpio(VirtualGpio::new(ChipFamily::Stm32F1), &RESERVED_BOARD);
        let pin = PinId::port(Port::B, 0);
        let description = gpio.describe(pin).unwrap();
        assert!(description.spec.flags.reserved);
        assert_eq!(description.spec.note, "onboard-led");
        for error in [
            gpio.configure(pin, PinConfig::default()).unwrap_err(),
            gpio.read(pin).unwrap_err(),
            gpio.write(pin, Level::Low).unwrap_err(),
        ] {
            assert!(matches!(error, GpioError::ReservedPin(_)), "{error:?}");
            assert!(
                error.message().contains("onboard-led"),
                "{}",
                error.message()
            );
        }
        // 底层虚拟后端未被触碰：该引脚仍未配置。
        assert_eq!(gpio.configured_count(), 0);
    }
}

/// Heap reserved by both firmware images.
pub const HEAP_BYTES: usize = 10 * 1024;
