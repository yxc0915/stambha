// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2015 Endless Mobile, Inc.
//! Realtek USB firmware staging adapted from pinned Linux `btrtl.c`/`btrtl.h`.
//! See NOTICE for exact provenance and limits. Explicit initialization
//! observes an exact USB/HCI/ROM/security profile, stages exact Provider images
//! and requires real download completions and post-upload version/address.
//! Readings no btrtl IC matches, as a warm reboot's running patch gives, are
//! dropped once with 0xfc66 and read again, as `btrtl_initialize` does.
//! This establishes observed protocol execution, never vendor authentication,
//! radio validation or guest services. Generic firmware status is unchanged.
//! [`scan()`] is a bounded passive LE scan through an initialized controller,
//! for the host check; it counts advertisers and keeps no address.
mod firmware;
mod identity;
mod initialize;
pub mod media;
mod scan;
mod v2;
pub use firmware::{Configuration, Fragment, Patch, Project, Staged};
pub use identity::{Container, Identity, LocalVersion, UsbIdentity};
pub use scan::{MAX_ADVERTISERS, ScanReport, scan};
pub use v2::{ExtensionRecord, SectionObservation, SubsectionObservation, V2Metadata, V2Patch};

/// Malformed or explicitly unsupported Realtek input. Parsing never emits a
/// partially selected download or silently substitutes another ROM/project.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FormatError {
    Size,
    Signature,
    Extension,
    Project,
    PatchTable,
    PatchBounds,
    OverlappingPatches,
    DuplicateChip,
    MissingRom,
    ConfigHeader,
    ConfigEntry,
    OverlappingConfig,
    Section,
    Subsection,
    Security,
}
impl core::fmt::Display for FormatError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Realtek firmware format {self:?}")
    }
}
impl core::error::Error for FormatError {}

use super::{FirmwareReceipt, Hci, Io};
use alloc::{boxed::Box, vec::Vec};
pub type Result<T> = core::result::Result<T, Error>;

/// Exact config image or a named Missing error permitted by this
/// profile. Malformed/integrity/target failures can never enter OptionalMissing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigurationEvidence {
    Supplied(FirmwareReceipt),
    OptionalMissing(crate::firmware::Error),
}
/// Download return index kept without inventing an undocumented
/// echo rule. The pinned donor checks return shape, not index equality.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DownloadResponse {
    pub sent_index: u8,
    pub returned_index: u8,
}
/// Partial observed identity and immutable receipts survive every failure;
/// acknowledged commands never credit a ready or successfully booted image.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Attempt {
    /// The first identification, when no btrtl IC matched it and 0xfc66
    /// dropped the running patch; the fields below are the next one's.
    pub dropped: Option<FirmwareDrop>,
    pub version: Option<LocalVersion>,
    pub register_subversion: Option<u16>,
    pub register_revision: Option<u16>,
    pub rom_version: Option<u8>,
    pub security: Option<[u8; 2]>,
    pub identity: Option<Identity>,
    /// The absence of the profile's first image when a later one was asked
    /// for (`Identity::firmware_images`, btrtl.c:1204-1209).
    pub fallback: Option<crate::firmware::Error>,
    pub firmware: Option<FirmwareReceipt>,
    pub configuration: Option<core::result::Result<FirmwareReceipt, crate::firmware::Error>>,
    pub container_version: Option<ContainerVersion>,
    pub v2: Option<V2Metadata>,
    pub download: Vec<DownloadResponse>,
    pub after: Option<LocalVersion>,
}
/// A controller's first identification, which matched no btrtl IC, as a
/// controller a warm reboot left running its patch reads, and what came in
/// the 200 ms after the 0xfc66 that dropped the patch (btrtl.c:1140-1169).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FirmwareDrop {
    pub register_subversion: u16,
    pub register_revision: Option<u16>,
    pub version: LocalVersion,
    /// The wait's first events, whole; `event_count` counts all of them.
    pub events: Vec<Vec<u8>>,
    pub event_count: usize,
}
/// Container versions have different wire layouts. V2 keeps all eight raw
/// bytes in their original order; no truncation or invented scalar endianness.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContainerVersion {
    V1(u32),
    V2([u8; 8]),
}
/// Historical owned protocol/image evidence, not current transport/radio state
/// or vendor-signature authentication. No Image/provider/firmware-byte borrow.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnedReport {
    /// The identification before 0xfc66 dropped a running patch, if any.
    pub dropped: Option<Box<FirmwareDrop>>,
    pub before: Identity,
    pub after: LocalVersion,
    pub address: [u8; 6],
    /// The absence of the profile's first image, when `firmware` is a later
    /// one (btrtl.c:1204-1209).
    pub fallback: Option<Box<crate::firmware::Error>>,
    pub firmware: Box<FirmwareReceipt>,
    pub configuration: ConfigurationEvidence,
    pub container_version: ContainerVersion,
    /// Validated v2 hierarchy/control observations, absent for a v1 container.
    pub v2: Option<V2Metadata>,
    pub download: Vec<DownloadResponse>,
    /// The commands the controller's last completion let the host send,
    /// which a later exchange ([`scan()`]) starts from.
    pub credits: u8,
}
pub enum Error {
    Unsupported(&'static str),
    Protocol {
        requirement: &'static str,
        observed: Vec<u8>,
    },
    Format(FormatError),
    Resource(crate::firmware::Error),
    Controller {
        opcode: u16,
        status: u8,
        parameters: Vec<u8>,
    },
    Timeout(&'static str),
    Transport(super::Error),
    Attempt {
        cause: Box<Error>,
        observation: Box<Attempt>,
    },
    Cleanup {
        cause: Box<Error>,
        cleanup: super::Error,
    },
}
impl Error {
    fn protocol(requirement: &'static str, observed: &[u8]) -> Self {
        Self::Protocol {
            requirement,
            observed: observed.to_vec(),
        }
    }
}
impl From<FormatError> for Error {
    fn from(e: FormatError) -> Self {
        Self::Format(e)
    }
}
impl From<super::Error> for Error {
    fn from(e: super::Error) -> Self {
        Self::Transport(e)
    }
}
/// The failure line prints no byte of a malformed or refused response, which
/// can be a version or address read: its length alone
/// (`crate::bluetooth::redacted`).
impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let error = crate::bluetooth::redacted::Lists(self);
        write!(f, "Realtek Bluetooth initialization {error}")
    }
}
impl core::fmt::Debug for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        use crate::bluetooth::redacted::Bytes;
        match self {
            Self::Unsupported(what) => f.debug_tuple("Unsupported").field(what).finish(),
            Self::Protocol {
                requirement,
                observed,
            } => f
                .debug_struct("Protocol")
                .field("requirement", requirement)
                .field("observed", &Bytes(observed))
                .finish(),
            Self::Format(error) => f.debug_tuple("Format").field(error).finish(),
            Self::Resource(error) => f.debug_tuple("Resource").field(error).finish(),
            Self::Controller {
                opcode,
                status,
                parameters,
            } => f
                .debug_struct("Controller")
                .field("opcode", opcode)
                .field("status", status)
                .field("parameters", &Bytes(parameters))
                .finish(),
            Self::Timeout(what) => f.debug_tuple("Timeout").field(what).finish(),
            Self::Transport(error) => f.debug_tuple("Transport").field(error).finish(),
            Self::Attempt { cause, observation } => f
                .debug_struct("Attempt")
                .field("cause", cause)
                .field("observation", observation)
                .finish(),
            Self::Cleanup { cause, cleanup } => f
                .debug_struct("Cleanup")
                .field("cause", cause)
                .field("cleanup", cleanup)
                .finish(),
        }
    }
}
impl core::error::Error for Error {}

pub(super) fn is_candidate(device: &crate::usb::xhci::Device) -> bool {
    UsbIdentity::read(device).project().is_some()
}
/// Initialize an exclusively owned attached candidate exactly once through the
/// native consumer wrapper. Any failed candidate attempt closes/quarantines its
/// transport and preserves typed failure/partial receipts; rebind is required.
/// Unsupported running variants are refused, never dropped or guessed ready.
#[expect(
    clippy::result_large_err,
    reason = "The shared error preserves exact source and cleanup causes without allocating on propagation."
)]
pub fn initialize<B: Io>(
    hci: &mut Hci<B>,
    provider: &dyn crate::firmware::Provider,
) -> Result<OwnedReport> {
    initialize::run(hci, provider)
}

#[cfg(test)]
mod tests;
