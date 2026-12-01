//! What OSflux needs from the operating system to find, read and write
//! drives, behind one trait.
//!
//! The engine, the command line and OSflux Studio go through
//! [`current`] and never call a system's API themselves, so supporting
//! another system means implementing [`Platform`] for it, with nothing else
//! to change. Windows has an implementation; every other system gets
//! [`Unsupported`], which lists no drives and opens none, so nothing can be
//! written there by accident.

use crate::device::{
    BlockDevice, BusyVolumes, DeviceError, DeviceRead, DeviceResult, PhysicalDevice,
};

pub trait Platform: Sync {
    /// The system's name, for messages: "Windows".
    fn name(&self) -> &'static str;

    /// Every whole drive the system shows, with what it reports about each.
    /// Drives that cannot be inspected are listed with less detail, never
    /// left out, so the engine can explain why it refuses them.
    fn list_drives(&self) -> Vec<PhysicalDevice>;

    /// Opens a whole drive for reading only. Nothing is locked or
    /// dismounted, so its volumes stay usable meanwhile.
    fn open_for_reading(&self, path: &str) -> DeviceResult<Box<dyn DeviceRead>>;

    /// Opens a whole drive for writing, taking it away from the volumes on
    /// it, and handling a volume that stays in use as `busy_volumes` says.
    fn open_for_writing(
        &self,
        path: &str,
        busy_volumes: BusyVolumes,
    ) -> DeviceResult<Box<dyn BlockDevice>>;

    /// Whether this process has the rights writing a whole drive needs:
    /// Administrator on Windows, root elsewhere. Only for what to show; a
    /// drive that does not open for writing is the final word.
    fn is_elevated(&self) -> bool;
}

/// The platform OSflux is running on.
pub fn current() -> &'static dyn Platform {
    #[cfg(windows)]
    {
        &crate::device::windows::WindowsPlatform
    }
    #[cfg(not(windows))]
    {
        &UNSUPPORTED
    }
}

/// A system OSflux cannot reach drives on yet: Linux and macOS, for now.
pub struct Unsupported {
    name: &'static str,
}

#[cfg(not(windows))]
static UNSUPPORTED: Unsupported = Unsupported {
    name: if cfg!(target_os = "linux") {
        "Linux"
    } else if cfg!(target_os = "macos") {
        "macOS"
    } else {
        "this system"
    },
};

impl Unsupported {
    #[cfg(test)]
    const fn named(name: &'static str) -> Self {
        Self { name }
    }
}

impl Platform for Unsupported {
    fn name(&self) -> &'static str {
        self.name
    }

    fn list_drives(&self) -> Vec<PhysicalDevice> {
        Vec::new()
    }

    fn open_for_reading(&self, _path: &str) -> DeviceResult<Box<dyn DeviceRead>> {
        Err(DeviceError::Unsupported {
            operation: "reading a drive",
        })
    }

    fn open_for_writing(
        &self,
        _path: &str,
        _busy_volumes: BusyVolumes,
    ) -> DeviceResult<Box<dyn BlockDevice>> {
        Err(DeviceError::Unsupported {
            operation: "writing a drive",
        })
    }

    fn is_elevated(&self) -> bool {
        crate::privilege::is_elevated()
    }
}

#[cfg(test)]
mod tests {
    use super::{Platform, Unsupported};
    use crate::device::{BusyVolumes, DeviceError};

    #[test]
    fn an_unsupported_system_lists_no_drives_and_opens_none() {
        let platform = Unsupported::named("Linux");

        assert_eq!(platform.name(), "Linux");
        assert!(platform.list_drives().is_empty());
        assert!(matches!(
            platform.open_for_reading("/dev/sdb").err(),
            Some(DeviceError::Unsupported { .. })
        ));
        assert!(matches!(
            platform
                .open_for_writing("/dev/sdb", BusyVolumes::Refuse)
                .err(),
            Some(DeviceError::Unsupported { .. })
        ));
    }

    #[test]
    fn the_current_platform_is_named() {
        let name = super::current().name();
        assert!(!name.is_empty());
        if cfg!(windows) {
            assert_eq!(name, "Windows");
        }
    }
}
