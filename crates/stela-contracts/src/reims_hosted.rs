//! Guest-physical apertures for a copy-only hosted Reims device.
//!
//! The host transport owns the outer PCI resources. The inner guest sees the
//! graphics registers below MSI-X, the command region and the doorbell pages.
//! MSI-X and the guest's own RAM have separate ownership and are not forwarded.
use alloc::boxed::Box;

use crate::{
    Refusal,
    bus::{self, Access, AdvancePolicy, Bus, DeviceId, Direction, MapError, MmioDevice, MmioError, Width},
    interrupt::{AicInput, Wire},
};

/// Values from Reims graphics wire version 2 and its C transport header.
const MAGIC: u64 = 1481000786;
const VERSION: u64 = 2;
const SURFACE_PAGES: u64 = 1;
const POOL_FEATURES_HI: u64 = (1 << 25) | (1 << 27);
const DOORBELL_PAGES_HI: u64 = 1 << (46 - 32);
pub const REGISTER_BYTES: u64 = 2048;
pub const REGION_BYTES: u64 = 1 << 30;
pub const DOORBELL_BYTES: u64 = 4 << 20;
/// Outer QEMU's hosted-only interrupt readouts in BAR4.
pub const HOST_IRQ_SIGNATURE_OFFSET: u64 = DOORBELL_BYTES - 8;
pub const HOST_IRQ_GENERATION_OFFSET: u64 = DOORBELL_BYTES - 4;
pub const HOST_IRQ_SIGNATURE: u32 = 0x5249_5251;
/// Guest read returns the observed generation. A matching write acknowledges it.
pub const GUEST_IRQ_TOKEN: u64 = REGISTER_BYTES - 4;
const ARM_PAGE: u64 = 16 << 10;
// 250 us in the guest system counter's 24 MHz ticks.
const IRQ_POLL_TICKS: u64 = 6000;

// Separate device offsets distinguish the three guest-physical mappings.
const REGION_OFFSET: u64 = 1 << 32;
const DOORBELL_OFFSET: u64 = 2 << 32;
const NAME: &str = "Reims hosted graphics";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Bar {
    Registers,
    Region,
    Doorbells,
}

/// The service that owns the outer device's three BARs. Values occupy the low
/// bytes in little-endian order. Implementations must preserve the order in
/// which the bus calls them and use the publication semantics of the wire.
pub trait Transport {
    fn read(&mut self, bar: Bar, offset: u64, width: Width) -> Result<u64, Refusal>;
    fn write(&mut self, bar: Bar, offset: u64, width: Width, value: u64) -> Result<(), Refusal>;

    /// A wrapping counter published by the host after it writes completion
    /// data. None means the transport has no notification channel.
    fn interrupt_generation(&mut self) -> Result<Option<u32>, Refusal> {
        Ok(None)
    }
}

/// The ARM guest's physical bases, aligned to its 16 KiB page.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Apertures {
    pub registers: u64,
    pub region: u64,
    pub doorbells: u64,
}

impl Apertures {
    /// Place the 1 GiB region first, followed by the registers and doorbells.
    pub fn at(base: u64) -> Option<Self> {
        if base == 0 || !base.is_multiple_of(REGION_BYTES) {
            return None;
        }
        let registers = base.checked_add(REGION_BYTES)?;
        let doorbells = registers.checked_add(DOORBELL_BYTES)?;
        doorbells.checked_add(DOORBELL_BYTES)?;
        Some(Self { registers, region: base, doorbells })
    }

    /// Whether any of the device's three mappings intersects a RAM range.
    pub fn overlaps(self, start: u64, bytes: u64) -> bool {
        bytes != 0
            && [
                (self.registers, REGISTER_BYTES),
                (self.region, REGION_BYTES),
                (self.doorbells, DOORBELL_BYTES),
            ]
            .into_iter()
            .any(|(base, size)| {
                base < start.saturating_add(bytes) && start < base.saturating_add(size)
            })
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum InstallError {
    Alignment,
    WireVersion,
    GuestRamFeatures,
    ControlGeometry,
    InterruptUnavailable,
    InterruptInput,
    Transport(Refusal),
    Mapping(MapError),
}

/// Check the outer device's protocol before exposing it to the ARM guest.
pub fn validate_wire(transport: &mut impl Transport) -> Result<(), InstallError> {
    let mut register =
        |offset| transport.read(Bar::Registers, offset, Width::Word).map_err(InstallError::Transport);
    if register(0)? != MAGIC || register(4)? != VERSION {
        return Err(InstallError::WireVersion);
    }
    let lo = register(8)?;
    let hi = register(12)?;
    if lo & SURFACE_PAGES != 0 || hi & POOL_FEATURES_HI != 0 {
        return Err(InstallError::GuestRamFeatures);
    }
    if hi & DOORBELL_PAGES_HI == 0 || register(20)? != REGION_BYTES || register(24)? != 0 {
        return Err(InstallError::ControlGeometry);
    }
    Ok(())
}

/// Install the three ranges as one bus owner. The outer device must advertise
/// the command region and doorbells without importing the inner guest's RAM.
pub fn install(
    bus: &mut Bus,
    addresses: Apertures,
    transport: impl Transport + 'static,
) -> Result<DeviceId, InstallError> {
    install_inner(bus, addresses, transport, None, false)
}

/// Install the device with a level AIC input serviced through GUEST_IRQ_TOKEN.
pub fn install_with_interrupt(
    bus: &mut Bus,
    addresses: Apertures,
    transport: impl Transport + 'static,
    input: AicInput,
) -> Result<DeviceId, InstallError> {
    install_inner(bus, addresses, transport, Some(input), false)
}

/// Install only registers and doorbells on the MMIO bus when BAR2 (the command
/// and allocation region) is mapped directly in guest physical RAM.
pub fn install_direct_region(
    bus: &mut Bus,
    addresses: Apertures,
    transport: impl Transport + 'static,
) -> Result<DeviceId, InstallError> {
    install_inner(bus, addresses, transport, None, true)
}

/// [`install_direct_region`] with a level AIC input serviced through GUEST_IRQ_TOKEN.
pub fn install_direct_region_with_interrupt(
    bus: &mut Bus,
    addresses: Apertures,
    transport: impl Transport + 'static,
    input: AicInput,
) -> Result<DeviceId, InstallError> {
    install_inner(bus, addresses, transport, Some(input), true)
}

fn install_inner(
    bus: &mut Bus,
    addresses: Apertures,
    mut transport: impl Transport + 'static,
    input: Option<AicInput>,
    direct_region: bool,
) -> Result<DeviceId, InstallError> {
    if [addresses.registers, addresses.region, addresses.doorbells]
        .into_iter()
        .any(|address| !address.is_multiple_of(ARM_PAGE))
    {
        return Err(InstallError::Alignment);
    }
    validate_wire(&mut transport)?;
    let irq = if let Some(input) = input {
        let seen = transport
            .interrupt_generation()
            .map_err(InstallError::Transport)?
            .ok_or(InstallError::InterruptUnavailable)?;
        Some(Interrupt { input, seen, next_poll: 0 })
    } else {
        None
    };
    let device = Box::new(Device { transport, irq });
    if direct_region {
        bus.install(
            device,
            &[
                (addresses.registers, REGISTER_BYTES, 0),
                (addresses.doorbells, DOORBELL_BYTES, DOORBELL_OFFSET),
            ],
        )
        .map_err(InstallError::Mapping)
    } else {
        bus.install(
            device,
            &[
                (addresses.registers, REGISTER_BYTES, 0),
                (addresses.region, REGION_BYTES, REGION_OFFSET),
                (addresses.doorbells, DOORBELL_BYTES, DOORBELL_OFFSET),
            ],
        )
        .map_err(InstallError::Mapping)
    }
}

struct Device<T> {
    transport: T,
    irq: Option<Interrupt>,
}

struct Interrupt {
    input: AicInput,
    seen: u32,
    next_poll: u64,
}

fn register(offset: u64, width: Width, direction: Direction) -> Result<(Bar, u64), MmioError> {
    if (REGION_OFFSET..REGION_OFFSET + REGION_BYTES).contains(&offset) {
        return Ok((Bar::Region, offset - REGION_OFFSET));
    }
    if width == Width::Word {
        if offset < REGISTER_BYTES {
            return Ok((Bar::Registers, offset));
        }
        if (DOORBELL_OFFSET..DOORBELL_OFFSET + DOORBELL_BYTES).contains(&offset) {
            return Ok((Bar::Doorbells, offset - DOORBELL_OFFSET));
        }
    }
    Err(bus::refuse(
        NAME,
        offset,
        width,
        direction,
        "graphics registers and doorbells take 32-bit accesses",
    ))
}

impl<T: Transport + 'static> MmioDevice for Device<T> {
    fn name(&self) -> &'static str {
        NAME
    }

    fn advance_policy(&self) -> AdvancePolicy {
        if self.irq.is_some() {
            AdvancePolicy::Always
        } else {
            AdvancePolicy::Passive
        }
    }

    fn advance(&mut self, access: &mut Access<'_>) -> Result<Option<u64>, MmioError> {
        let Some(irq) = &mut self.irq else {
            return Ok(None);
        };
        if access.now >= irq.next_poll {
            let generation = self.transport.interrupt_generation().map_err(|error| {
                bus::refuse(NAME, GUEST_IRQ_TOKEN, Width::Word, Direction::Read, error)
            })?;
            let Some(generation) = generation else {
                return Err(bus::refuse(
                    NAME, GUEST_IRQ_TOKEN, Width::Word, Direction::Read,
                    "the host notification channel disappeared",
                ));
            };
            if generation != irq.seen {
                irq.seen = generation;
                access.interrupts.set_level(Wire::Aic(irq.input), true);
            }
            irq.next_poll = access.now.saturating_add(IRQ_POLL_TICKS);
        }
        Ok(Some(irq.next_poll))
    }

    fn read(&mut self, offset: u64, width: Width, _: &mut Access<'_>) -> Result<u64, MmioError> {
        let (bar, at) = register(offset, width, Direction::Read)?;
        if let Some(irq) = &self.irq
            && bar == Bar::Registers
            && at == GUEST_IRQ_TOKEN
        {
            return Ok(u64::from(irq.seen));
        }
        self.transport
            .read(bar, at, width)
            .map_err(|error| bus::refuse(NAME, offset, width, Direction::Read, error))
    }

    fn write(
        &mut self,
        offset: u64,
        width: Width,
        value: u64,
        access: &mut Access<'_>,
    ) -> Result<(), MmioError> {
        let (bar, at) = register(offset, width, Direction::Write)?;
        if let Some(irq) = &self.irq
            && bar == Bar::Registers
            && at == GUEST_IRQ_TOKEN
        {
            if value as u32 == irq.seen {
                access.interrupts.set_level(Wire::Aic(irq.input), false);
            }
            return Ok(());
        }
        self.transport
            .write(bar, at, width, value)
            .map_err(|error| bus::refuse(NAME, offset, width, Direction::Write, error))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interrupt::InterruptLatch;
    use alloc::{rc::Rc, vec::Vec};
    use core::cell::{Cell, RefCell};

    const ADDRESSES: Apertures = Apertures {
        registers: 0x2000_0000,
        region: 0x4000_0000,
        doorbells: 0x8040_0000,
    };

    type Writes = Rc<RefCell<Vec<(Bar, u64, Width, u64)>>>;

    struct FakeHost {
        surface_pages: bool,
        writes: Writes,
        generation: Option<Rc<Cell<u32>>>,
    }

    impl Transport for FakeHost {
        fn read(&mut self, bar: Bar, offset: u64, _: Width) -> Result<u64, Refusal> {
            Ok(match (bar, offset) {
                (Bar::Registers, 0) => MAGIC,
                (Bar::Registers, 4) => VERSION,
                (Bar::Registers, 8) => u64::from(self.surface_pages),
                (Bar::Registers, 12) => DOORBELL_PAGES_HI,
                (Bar::Registers, 20) => REGION_BYTES,
                (Bar::Region, 256) => 0x4433_2211,
                _ => 0,
            })
        }

        fn write(&mut self, bar: Bar, offset: u64, width: Width, value: u64) -> Result<(), Refusal> {
            self.writes.borrow_mut().push((bar, offset, width, value));
            Ok(())
        }

        fn interrupt_generation(&mut self) -> Result<Option<u32>, Refusal> {
            Ok(self.generation.as_deref().map(Cell::get))
        }
    }

    #[test]
    fn forwards_the_three_graphics_apertures_excluding_outer_msix() {
        let writes = Writes::default();
        let mut bus = Bus::new();
        let host = FakeHost {
            surface_pages: false,
            writes: Rc::clone(&writes),
            generation: None,
        };
        install(&mut bus, ADDRESSES, host).unwrap();
        let mut interrupts = InterruptLatch::new();
        let mut access = Access::new(0, 0, &mut interrupts);
        assert_eq!(bus.read(ADDRESSES.registers, Width::Word, &mut access), Ok(MAGIC));
        assert_eq!(bus.read(ADDRESSES.region + 256, Width::Word, &mut access), Ok(0x4433_2211));
        assert!(bus.write(ADDRESSES.registers + 32, Width::Word, 0, &mut access).is_ok());
        assert!(bus.write(ADDRESSES.region + 8, Width::Double, 16, &mut access).is_ok());
        assert!(bus.write(ADDRESSES.doorbells + ARM_PAGE, Width::Word, 5, &mut access).is_ok());
        assert!(matches!(
            bus.write(ADDRESSES.registers + REGISTER_BYTES, Width::Word, 0, &mut access),
            Err(MmioError::Unmapped { .. })
        ));
        assert!(matches!(
            bus.write(ADDRESSES.doorbells, Width::Byte, 1, &mut access),
            Err(MmioError::Unsupported { .. })
        ));
        assert_eq!(
            &*writes.borrow(),
            &[
                (Bar::Registers, 32, Width::Word, 0),
                (Bar::Region, 8, Width::Double, 16),
                (Bar::Doorbells, ARM_PAGE, Width::Word, 5),
            ]
        );
    }

    #[test]
    fn refuses_outer_ram_features_and_conflicts_before_mapping_any_aperture() {
        let mut bus = Bus::new();
        let host = |surface_pages| FakeHost {
            surface_pages,
            writes: Writes::default(),
            generation: None,
        };
        assert_eq!(install(&mut bus, ADDRESSES, host(true)), Err(InstallError::GuestRamFeatures));
        assert_eq!(bus.name_at(ADDRESSES.registers), None);
        let conflict = Apertures { doorbells: ADDRESSES.region, ..ADDRESSES };
        assert_eq!(
            install(&mut bus, conflict, host(false)),
            Err(InstallError::Mapping(MapError::ProposedOverlap))
        );
        assert_eq!(bus.name_at(ADDRESSES.registers), None);
        assert_eq!(bus.name_at(ADDRESSES.region), None);
    }

    #[test]
    fn a_stale_irq_ack_keeps_an_observed_completion_pending() {
        let generation = Rc::new(Cell::new(u32::MAX));
        let mut bus = Bus::new();
        let input = AicInput::new(0, 740);
        let host = FakeHost {
            surface_pages: false,
            writes: Writes::default(),
            generation: Some(Rc::clone(&generation)),
        };
        install_with_interrupt(&mut bus, ADDRESSES, host, input).unwrap();
        let mut latch = InterruptLatch::new();
        let token = ADDRESSES.registers + GUEST_IRQ_TOKEN;
        let mut access = Access::new(0, 0, &mut latch);
        assert_eq!(bus.advance(&mut access), Ok(Some(IRQ_POLL_TICKS)));
        assert!(latch.take_aic_inputs().is_empty());

        generation.set(0);
        let mut access = Access::new(0, IRQ_POLL_TICKS, &mut latch);
        assert_eq!(bus.advance(&mut access), Ok(Some(2 * IRQ_POLL_TICKS)));
        assert_eq!(bus.read(token, Width::Word, &mut access), Ok(0));
        assert_eq!(latch.take_aic_inputs().as_slice(), &[(input, true)]);

        generation.set(1);
        let mut access = Access::new(0, 2 * IRQ_POLL_TICKS, &mut latch);
        assert_eq!(bus.advance(&mut access), Ok(Some(3 * IRQ_POLL_TICKS)));
        bus.write(token, Width::Word, 0, &mut access).unwrap();
        assert!(latch.take_aic_inputs().is_empty());

        let mut access = Access::new(0, 2 * IRQ_POLL_TICKS, &mut latch);
        bus.write(token, Width::Word, 1, &mut access).unwrap();
        assert_eq!(latch.take_aic_inputs().as_slice(), &[(input, false)]);
    }
}
