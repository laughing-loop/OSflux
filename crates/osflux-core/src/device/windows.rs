use std::collections::HashMap;
use std::time::Duration;

use windows::core::PCWSTR;
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW,
    SetupDiGetDeviceInstanceIdW, SetupDiGetDeviceInterfaceDetailW,
    SetupDiGetDeviceRegistryPropertyW, DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, HDEVINFO,
    SPDRP_FRIENDLYNAME, SP_DEVICE_INTERFACE_DATA, SP_DEVICE_INTERFACE_DETAIL_DATA_W,
    SP_DEVINFO_DATA,
};
use windows::Win32::Foundation::HWND;
use windows::Win32::Foundation::{CloseHandle, ERROR_NOT_READY, ERROR_NO_MORE_FILES, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FindFirstVolumeW, FindNextVolumeW, FindVolumeClose, FlushFileBuffers,
    FILE_ATTRIBUTE_NORMAL, FILE_DEVICE_DISK, FILE_FLAGS_AND_ATTRIBUTES, FILE_FLAG_OVERLAPPED,
    FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, OPEN_EXISTING,
};
use windows::Win32::System::Ioctl::{
    PropertyStandardQuery, StorageDeviceProperty, DISK_GEOMETRY, FSCTL_DISMOUNT_VOLUME,
    FSCTL_LOCK_VOLUME, GET_LENGTH_INFORMATION, GUID_DEVINTERFACE_DISK,
    IOCTL_DISK_GET_DRIVE_GEOMETRY, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX, IOCTL_DISK_GET_LENGTH_INFO,
    IOCTL_DISK_UPDATE_PROPERTIES, IOCTL_STORAGE_GET_DEVICE_NUMBER, IOCTL_STORAGE_QUERY_PROPERTY,
    STORAGE_DEVICE_NUMBER, STORAGE_PROPERTY_QUERY,
};
use windows::Win32::System::IO::DeviceIoControl;

use super::disk_metadata::{disk_metadata, parse_storage_descriptor, StorageDescriptor};
use super::{
    BlockDevice, BusyVolumes, DeviceAccess, DeviceError, DeviceRead, DeviceResult, PhysicalDevice,
};
use crate::windows_io::{control_overlapped, query_overlapped, read_overlapped, write_overlapped};

const DEFAULT_SCAN_LIMIT: u32 = 32;
const VOLUME_LOCK_ATTEMPTS: u32 = 20;
const VOLUME_LOCK_RETRY_DELAY: Duration = Duration::from_millis(250);
const FORCED_DISMOUNT_ROUNDS: u32 = 5;
const REMOUNT_ATTEMPTS: u32 = 20;
const REMOUNT_RETRY_DELAY: Duration = Duration::from_millis(100);
const MAX_VOLUME_NAME_CHARS: usize = 260;
const MAX_VOLUME_EXTENTS: usize = 32;
const DISK_EXTENTS_HEADER_SIZE: usize = 8;
const DISK_EXTENT_SIZE: usize = 24;
/// Room for a `STORAGE_DEVICE_DESCRIPTOR` and its strings.
const DESCRIPTOR_BUFFER_BYTES: usize = 4096;

pub struct WindowsBlockDevice {
    handle: HANDLE,
    // Windows refuses raw writes to sectors of a mounted volume, so every
    // volume on the disk stays locked and dismounted while it is open.
    // Closing these handles releases the locks.
    locked_volumes: Vec<LockedVolume>,
}

impl BlockDevice for WindowsBlockDevice {
    fn open(path: &str) -> DeviceResult<Self> {
        Self::open_with(path, BusyVolumes::Refuse)
    }

    fn open_with(path: &str, busy_volumes: BusyVolumes) -> DeviceResult<Self> {
        let handle = open_handle(
            path,
            FILE_GENERIC_READ.0 | FILE_GENERIC_WRITE.0,
            FILE_FLAG_OVERLAPPED | FILE_ATTRIBUTE_NORMAL,
        )
        .map_err(|error| DeviceError::Open {
            path: path.to_string(),
            message: error.to_string(),
        })?;
        // Built before the remaining steps so the handle is closed if one fails.
        let mut device = Self {
            handle,
            locked_volumes: Vec::new(),
        };

        let device_number: STORAGE_DEVICE_NUMBER =
            query_overlapped(handle, IOCTL_STORAGE_GET_DEVICE_NUMBER).map_err(|error| {
                DeviceError::Open {
                    path: path.to_string(),
                    message: format!("could not read the disk number: {error}"),
                }
            })?;

        // Only whole physical disks are opened for writing. A single volume or
        // a file on a disk can answer the same query with a partition number.
        if !is_whole_disk(&device_number) {
            return Err(DeviceError::Open {
                path: path.to_string(),
                message: "not a whole physical disk".to_string(),
            });
        }

        device.locked_volumes = lock_disk_volumes(device_number.DeviceNumber, busy_volumes)?;

        Ok(device)
    }

    fn write_at(&self, offset: u64, buffer: &[u8]) -> DeviceResult<usize> {
        let written =
            write_overlapped(self.handle, buffer, offset).map_err(|error| DeviceError::Io {
                operation: "write_at",
                message: error.to_string(),
            })?;

        if written != buffer.len() {
            return Err(DeviceError::Io {
                operation: "write_at",
                message: format!(
                    "wrote {written} of {} bytes at offset {offset}",
                    buffer.len()
                ),
            });
        }

        Ok(written)
    }

    fn read_at(&self, offset: u64, buffer: &mut [u8]) -> DeviceResult<usize> {
        let read =
            read_overlapped(self.handle, buffer, offset).map_err(|error| DeviceError::Io {
                operation: "read_at",
                message: error.to_string(),
            })?;

        if read != buffer.len() {
            return Err(DeviceError::Io {
                operation: "read_at",
                message: format!("read {read} of {} bytes at offset {offset}", buffer.len()),
            });
        }

        Ok(read)
    }

    fn flush(&self) -> DeviceResult<()> {
        unsafe { FlushFileBuffers(self.handle) }.map_err(|error| DeviceError::Io {
            operation: "flush",
            message: error.to_string(),
        })
    }

    fn size(&self) -> DeviceResult<u64> {
        let length: GET_LENGTH_INFORMATION =
            query_overlapped(self.handle, IOCTL_DISK_GET_LENGTH_INFO).map_err(|error| {
                DeviceError::Io {
                    operation: "size",
                    message: error.to_string(),
                }
            })?;

        u64::try_from(length.Length).map_err(|_| DeviceError::Io {
            operation: "size",
            message: "device length unavailable".to_string(),
        })
    }

    fn logical_sector_size(&self) -> DeviceResult<u32> {
        query_sector_size(self.handle)
    }
}

impl Drop for WindowsBlockDevice {
    fn drop(&mut self) {
        // Best effort: have Windows re-read the partition table so the new
        // partitions appear once the volume locks are released.
        let _ = control_overlapped(self.handle, IOCTL_DISK_UPDATE_PROPERTIES);
        close_handle(self.handle);
        // `locked_volumes` drops after this, so the locks outlive the disk handle.
    }
}

/// A whole drive opened for reading only. Unlike [`WindowsBlockDevice`] it
/// leaves the drive's volumes mounted and usable.
pub struct WindowsReadOnlyDevice {
    handle: HANDLE,
    size_bytes: u64,
    sector_size_bytes: u32,
}

impl WindowsReadOnlyDevice {
    pub fn open(path: &str) -> DeviceResult<Self> {
        let open_error = |message: String| DeviceError::Open {
            path: path.to_string(),
            message,
        };
        let handle = open_handle(
            path,
            FILE_GENERIC_READ.0,
            FILE_FLAG_OVERLAPPED | FILE_ATTRIBUTE_NORMAL,
        )
        .map_err(|error| open_error(error.to_string()))?;
        // Built first so the handle is closed if a later step fails.
        let mut device = Self {
            handle,
            size_bytes: 0,
            sector_size_bytes: 512,
        };

        let device_number: STORAGE_DEVICE_NUMBER =
            query_overlapped(handle, IOCTL_STORAGE_GET_DEVICE_NUMBER)
                .map_err(|error| open_error(format!("could not read the disk number: {error}")))?;
        if !is_whole_disk(&device_number) {
            return Err(open_error("not a whole physical disk".to_string()));
        }

        let length: GET_LENGTH_INFORMATION =
            query_overlapped(handle, IOCTL_DISK_GET_LENGTH_INFO)
                .map_err(|error| open_error(format!("could not read the drive size: {error}")))?;
        device.size_bytes = u64::try_from(length.Length)
            .map_err(|_| open_error("the drive reported a negative size".to_string()))?;
        device.sector_size_bytes = query_sector_size(handle)?;

        Ok(device)
    }
}

impl DeviceRead for WindowsReadOnlyDevice {
    fn read_exact_at(&self, offset: u64, buffer: &mut [u8]) -> DeviceResult<()> {
        let read =
            read_overlapped(self.handle, buffer, offset).map_err(|error| DeviceError::Io {
                operation: "read_at",
                message: error.to_string(),
            })?;
        if read != buffer.len() {
            return Err(DeviceError::Io {
                operation: "read_at",
                message: format!("read {read} of {} bytes at offset {offset}", buffer.len()),
            });
        }
        Ok(())
    }

    fn size_bytes(&self) -> DeviceResult<u64> {
        Ok(self.size_bytes)
    }

    fn sector_size_bytes(&self) -> DeviceResult<u32> {
        Ok(self.sector_size_bytes)
    }
}

impl Drop for WindowsReadOnlyDevice {
    fn drop(&mut self) {
        close_handle(self.handle);
    }
}

fn query_sector_size(handle: HANDLE) -> DeviceResult<u32> {
    let geometry: DISK_GEOMETRY =
        query_overlapped(handle, IOCTL_DISK_GET_DRIVE_GEOMETRY).map_err(|error| {
            DeviceError::Io {
                operation: "read the sector size",
                message: error.to_string(),
            }
        })?;
    match geometry.BytesPerSector {
        512 | 1024 | 2048 | 4096 => Ok(geometry.BytesPerSector),
        other => Err(DeviceError::Io {
            operation: "read the sector size",
            message: format!("unexpected sector size {other}"),
        }),
    }
}

struct LockedVolume {
    handle: HANDLE,
}

impl Drop for LockedVolume {
    fn drop(&mut self) {
        close_handle(self.handle);
    }
}

struct VolumeSearch(HANDLE);

impl Drop for VolumeSearch {
    fn drop(&mut self) {
        unsafe {
            let _ = FindVolumeClose(self.0);
        }
    }
}

fn is_whole_disk(device_number: &STORAGE_DEVICE_NUMBER) -> bool {
    device_number.DeviceType == FILE_DEVICE_DISK.0 && device_number.PartitionNumber == 0
}

fn lock_disk_volumes(
    disk_number: u32,
    busy_volumes: BusyVolumes,
) -> DeviceResult<Vec<LockedVolume>> {
    // On failure the volumes locked so far drop here and are released.
    volumes_on_disk(disk_number)?
        .iter()
        .map(|volume| lock_and_dismount_volume(volume, busy_volumes))
        .collect()
}

fn volumes_on_disk(disk_number: u32) -> DeviceResult<Vec<String>> {
    let mut name = [0u16; MAX_VOLUME_NAME_CHARS];
    let search = unsafe { FindFirstVolumeW(&mut name) }.map_err(|error| DeviceError::Io {
        operation: "list volumes",
        message: error.to_string(),
    })?;
    let search = VolumeSearch(search);
    let mut volumes = Vec::new();

    loop {
        let volume = wide_to_string(&name);
        if volume_disk_numbers(&volume).contains(&disk_number) {
            volumes.push(volume);
        }

        if let Err(error) = unsafe { FindNextVolumeW(search.0, &mut name) } {
            if error.code() == ERROR_NO_MORE_FILES.to_hresult() {
                return Ok(volumes);
            }

            return Err(DeviceError::Io {
                operation: "list volumes",
                message: error.to_string(),
            });
        }
    }
}

/// Disk numbers a volume sits on. Volumes that cannot be opened or queried,
/// such as an empty card reader, are skipped: if one did sit on the target,
/// Windows would refuse writes to its sectors, so skipping it fails safe.
fn volume_disk_numbers(volume_name: &str) -> Vec<u32> {
    let device_path = volume_name.trim_end_matches('\\');
    let Ok(handle) = open_handle(device_path, 0, FILE_ATTRIBUTE_NORMAL) else {
        return Vec::new();
    };

    let mut buffer = vec![0u8; DISK_EXTENTS_HEADER_SIZE + MAX_VOLUME_EXTENTS * DISK_EXTENT_SIZE];
    let mut bytes_returned = 0u32;
    let result = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS,
            None,
            0,
            Some(buffer.as_mut_ptr().cast()),
            buffer.len() as u32,
            Some(&mut bytes_returned),
            None,
        )
    };
    close_handle(handle);

    if result.is_err() {
        return Vec::new();
    }

    let returned = (bytes_returned as usize).min(buffer.len());
    parse_disk_extent_numbers(&buffer[..returned])
}

/// Reads the disk numbers out of a `VOLUME_DISK_EXTENTS` result: a `u32`
/// count padded to 8 bytes, then 24-byte `DISK_EXTENT` records that each
/// start with a `u32` disk number.
fn parse_disk_extent_numbers(bytes: &[u8]) -> Vec<u32> {
    let Some(count) = bytes.get(0..4) else {
        return Vec::new();
    };
    let count = u32::from_le_bytes(count.try_into().unwrap()) as usize;

    (0..count.min(MAX_VOLUME_EXTENTS))
        .filter_map(|index| {
            let start = DISK_EXTENTS_HEADER_SIZE + index * DISK_EXTENT_SIZE;
            bytes
                .get(start..start + 4)
                .map(|number| u32::from_le_bytes(number.try_into().unwrap()))
        })
        .collect()
}

fn lock_and_dismount_volume(
    volume_name: &str,
    busy_volumes: BusyVolumes,
) -> DeviceResult<LockedVolume> {
    let device_path = volume_name.trim_end_matches('\\');
    let mut volume = open_volume(device_path)?;

    // Asking for the lock makes Windows tell the programs holding the volume
    // to let go. Explorer, antivirus scanners and indexers do, though often
    // only after a moment, so a busy volume is retried briefly.
    if let Err(error) = lock_with_retries(volume.handle) {
        match busy_volumes {
            BusyVolumes::Refuse => {
                return Err(DeviceError::InUse {
                    volume: device_path.to_string(),
                    message: error.to_string(),
                })
            }
            BusyVolumes::ForceDismount => volume = force_dismount_and_lock(volume, device_path)?,
        }
    }

    volume_control(volume.handle, FSCTL_DISMOUNT_VOLUME).map_err(|error| {
        volume_lock_error(device_path, format!("could not dismount it: {error}"))
    })?;

    Ok(volume)
}

fn lock_with_retries(handle: HANDLE) -> windows::core::Result<()> {
    let mut attempts = 1;
    loop {
        match volume_control(handle, FSCTL_LOCK_VOLUME) {
            Ok(()) => return Ok(()),
            Err(error) if attempts >= VOLUME_LOCK_ATTEMPTS => return Err(error),
            Err(_) => {
                attempts += 1;
                std::thread::sleep(VOLUME_LOCK_RETRY_DELAY);
            }
        }
    }
}

fn open_volume(device_path: &str) -> DeviceResult<LockedVolume> {
    let handle = open_handle(
        device_path,
        FILE_GENERIC_READ.0 | FILE_GENERIC_WRITE.0,
        FILE_ATTRIBUTE_NORMAL,
    )
    .map_err(|error| volume_lock_error(device_path, format!("could not open it: {error}")))?;
    Ok(LockedVolume { handle })
}

/// For a program that keeps the volume open after Windows asked it to let
/// go. Dismounting without the lock is documented to make every other
/// handle to the volume invalid. Each round first takes the lock with the
/// handle that dismounted the volume, as `chkdsk /X` does. If that fails,
/// the handle is closed and the volume opened again, which mounts it with
/// no other program attached, and the new handle takes the lock straight
/// away. A program that reopens the volume at once can win that race, so
/// it is tried a few times.
fn force_dismount_and_lock(volume: LockedVolume, device_path: &str) -> DeviceResult<LockedVolume> {
    let mut current = Some(volume);
    let mut last_error = String::new();
    for _ in 0..FORCED_DISMOUNT_ROUNDS {
        let volume = match current.take() {
            Some(volume) => volume,
            None => open_volume_when_ready(device_path)?,
        };
        // A volume that is already dismounted answers "not ready", which is
        // the state wanted here.
        if let Err(error) = volume_control(volume.handle, FSCTL_DISMOUNT_VOLUME) {
            if !is_not_ready(&error) {
                return Err(volume_lock_error(
                    device_path,
                    format!("could not force a dismount: {error}"),
                ));
            }
        }
        if volume_control(volume.handle, FSCTL_LOCK_VOLUME).is_ok() {
            return Ok(volume);
        }

        drop(volume);
        let fresh = open_volume_when_ready(device_path)?;
        match volume_control(fresh.handle, FSCTL_LOCK_VOLUME) {
            Ok(()) => return Ok(fresh),
            Err(error) => {
                last_error = error.to_string();
                current = Some(fresh);
            }
        }
    }
    Err(DeviceError::InUse {
        volume: device_path.to_string(),
        message: format!(
            "still in use after {FORCED_DISMOUNT_ROUNDS} forced dismounts: {last_error}"
        ),
    })
}

/// Opens the volume after a forced dismount. It can answer "not ready" for
/// a moment while it mounts again, so that is retried briefly.
fn open_volume_when_ready(device_path: &str) -> DeviceResult<LockedVolume> {
    let mut attempts = 1;
    loop {
        match open_handle(
            device_path,
            FILE_GENERIC_READ.0 | FILE_GENERIC_WRITE.0,
            FILE_ATTRIBUTE_NORMAL,
        ) {
            Ok(handle) => return Ok(LockedVolume { handle }),
            Err(error) if is_not_ready(&error) && attempts < REMOUNT_ATTEMPTS => {
                attempts += 1;
                std::thread::sleep(REMOUNT_RETRY_DELAY);
            }
            Err(error) => {
                return Err(volume_lock_error(
                    device_path,
                    format!("could not open it again after the forced dismount: {error}"),
                ))
            }
        }
    }
}

fn is_not_ready(error: &windows::core::Error) -> bool {
    error.code() == ERROR_NOT_READY.to_hresult()
}

fn volume_control(handle: HANDLE, control_code: u32) -> windows::core::Result<()> {
    // Without an OVERLAPPED structure Windows requires a bytes-returned pointer.
    let mut bytes_returned = 0u32;
    unsafe {
        DeviceIoControl(
            handle,
            control_code,
            None,
            0,
            None,
            0,
            Some(&mut bytes_returned),
            None,
        )
    }
}

fn volume_lock_error(device_path: &str, message: String) -> DeviceError {
    DeviceError::Io {
        operation: "lock volume",
        message: format!("{device_path}: {message}"),
    }
}

fn wide_to_string(buffer: &[u16]) -> String {
    let length = buffer
        .iter()
        .position(|character| *character == 0)
        .unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..length])
}

/// Windows, for [`crate::platform::current`]: drives through the storage
/// stack, raw access through `\.\PhysicalDriveN` handles.
pub(crate) struct WindowsPlatform;

impl crate::platform::Platform for WindowsPlatform {
    fn name(&self) -> &'static str {
        "Windows"
    }

    fn list_drives(&self) -> Vec<PhysicalDevice> {
        list_physical_devices()
    }

    fn open_for_reading(&self, path: &str) -> DeviceResult<Box<dyn DeviceRead>> {
        WindowsReadOnlyDevice::open(path).map(|device| Box::new(device) as Box<dyn DeviceRead>)
    }

    fn open_for_writing(
        &self,
        path: &str,
        busy_volumes: BusyVolumes,
    ) -> DeviceResult<Box<dyn BlockDevice>> {
        WindowsBlockDevice::open_with(path, busy_volumes)
            .map(|device| Box::new(device) as Box<dyn BlockDevice>)
    }

    fn is_elevated(&self) -> bool {
        crate::privilege::is_elevated()
    }
}

/// Every disk Windows lets OSflux open, with what the storage stack and
/// Plug and Play report about it. Nothing here needs PowerShell or WMI, so
/// listing drives works where scripts are blocked and never flashes a
/// console window.
pub fn list_physical_devices() -> Vec<PhysicalDevice> {
    let mut devices = scan_physical_devices(DEFAULT_SCAN_LIMIT);
    let devnodes = disk_devnodes();
    // When the system volume cannot be located, every disk counts as
    // holding it, so none can be erased by mistake.
    let system_disks = system_disk_numbers();

    for device in &mut devices {
        let descriptor = query_storage_descriptor(&device.path);
        let devnode = devnodes.get(&device.index);
        let size_bytes = device.size_bytes.or_else(|| query_disk_size(&device.path));
        let metadata = disk_metadata(
            device.index,
            descriptor.as_ref(),
            devnode.and_then(|node| node.friendly_name.clone()),
            devnode.and_then(|node| node.instance_id.clone()),
            size_bytes,
            system_disks
                .as_ref()
                .is_none_or(|disks| disks.contains(&device.index)),
        );
        apply_metadata(device, &metadata);
    }

    devices
}

/// What Plug and Play knows about a disk: its device-instance ID, which
/// names the port it is on, and the name Device Manager shows.
#[derive(Debug, Clone, Default)]
struct Devnode {
    instance_id: Option<String>,
    friendly_name: Option<String>,
}

/// The disks Plug and Play lists, by disk number, matched through each
/// disk interface's `IOCTL_STORAGE_GET_DEVICE_NUMBER`.
fn disk_devnodes() -> HashMap<u32, Devnode> {
    let mut devnodes = HashMap::new();
    // SAFETY: the device information set is destroyed below; every buffer
    // passed is sized as the call is told.
    unsafe {
        let Ok(set) = SetupDiGetClassDevsW(
            Some(&GUID_DEVINTERFACE_DISK),
            PCWSTR::null(),
            HWND(0),
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        ) else {
            return devnodes;
        };
        for member in 0.. {
            let mut interface = SP_DEVICE_INTERFACE_DATA {
                cbSize: std::mem::size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
                ..Default::default()
            };
            if SetupDiEnumDeviceInterfaces(
                set,
                None,
                &GUID_DEVINTERFACE_DISK,
                member,
                &mut interface,
            )
            .is_err()
            {
                break;
            }
            if let Some((number, devnode)) = interface_devnode(set, &interface) {
                devnodes.insert(number, devnode);
            }
        }
        let _ = SetupDiDestroyDeviceInfoList(set);
    }
    devnodes
}

/// The disk number and devnode details of one disk interface.
unsafe fn interface_devnode(
    set: HDEVINFO,
    interface: &SP_DEVICE_INTERFACE_DATA,
) -> Option<(u32, Devnode)> {
    let mut required = 0u32;
    let _ = SetupDiGetDeviceInterfaceDetailW(set, interface, None, 0, Some(&mut required), None);
    if !(8..=64 * 1024).contains(&required) {
        return None;
    }
    // u64s, so the detail structure is aligned as Windows expects.
    let mut buffer = vec![0u64; (required as usize).div_ceil(8)];
    let detail = buffer
        .as_mut_ptr()
        .cast::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
    (*detail).cbSize = std::mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
    let mut info = SP_DEVINFO_DATA {
        cbSize: std::mem::size_of::<SP_DEVINFO_DATA>() as u32,
        ..Default::default()
    };
    SetupDiGetDeviceInterfaceDetailW(
        set,
        interface,
        Some(detail),
        required,
        None,
        Some(&mut info),
    )
    .ok()?;
    // DevicePath follows the u32 cbSize.
    let path_units = (required as usize).saturating_sub(4) / 2;
    let path = std::slice::from_raw_parts(
        buffer.as_ptr().cast::<u8>().add(4).cast::<u16>(),
        path_units,
    );
    let path = wide_to_string(path);

    let handle = open_handle(&path, 0, FILE_ATTRIBUTE_NORMAL).ok()?;
    let number = query_device_number(handle);
    close_handle(handle);
    let number = number.filter(is_whole_disk)?;

    let mut id = [0u16; 512];
    let instance_id = SetupDiGetDeviceInstanceIdW(set, &info, Some(&mut id), None)
        .ok()
        .map(|_| wide_to_string(&id));
    let mut name = [0u8; 1024];
    let friendly_name = SetupDiGetDeviceRegistryPropertyW(
        set,
        &info,
        SPDRP_FRIENDLYNAME,
        None,
        Some(&mut name),
        None,
    )
    .ok()
    .map(|_| {
        let units: Vec<u16> = name
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        wide_to_string(&units)
    });

    Some((
        number.DeviceNumber,
        Devnode {
            instance_id,
            friendly_name,
        },
    ))
}

fn query_device_number(handle: HANDLE) -> Option<STORAGE_DEVICE_NUMBER> {
    let mut number = STORAGE_DEVICE_NUMBER::default();
    let mut returned = 0u32;
    // SAFETY: the output buffer is the structure itself, sized as passed.
    unsafe {
        DeviceIoControl(
            handle,
            IOCTL_STORAGE_GET_DEVICE_NUMBER,
            None,
            0,
            Some((&mut number as *mut STORAGE_DEVICE_NUMBER).cast()),
            std::mem::size_of::<STORAGE_DEVICE_NUMBER>() as u32,
            Some(&mut returned),
            None,
        )
    }
    .ok()?;
    Some(number)
}

/// The disk's `STORAGE_DEVICE_DESCRIPTOR`: bus, removable media, vendor,
/// product and serial. The query needs no access rights, so it works
/// without Administrator too.
fn query_storage_descriptor(path: &str) -> Option<StorageDescriptor> {
    let handle = open_handle(path, 0, FILE_ATTRIBUTE_NORMAL).ok()?;
    let query = STORAGE_PROPERTY_QUERY {
        PropertyId: StorageDeviceProperty,
        QueryType: PropertyStandardQuery,
        AdditionalParameters: [0],
    };
    let mut buffer = vec![0u8; DESCRIPTOR_BUFFER_BYTES];
    let mut returned = 0u32;
    // SAFETY: both buffers are sized as passed.
    let result = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_STORAGE_QUERY_PROPERTY,
            Some((&query as *const STORAGE_PROPERTY_QUERY).cast()),
            std::mem::size_of::<STORAGE_PROPERTY_QUERY>() as u32,
            Some(buffer.as_mut_ptr().cast()),
            buffer.len() as u32,
            Some(&mut returned),
            None,
        )
    };
    close_handle(handle);
    result.ok()?;
    let returned = (returned as usize).min(buffer.len());
    parse_storage_descriptor(&buffer[..returned])
}

/// The disk's size from its geometry, which needs no access rights: for a
/// disk OSflux may not read, as when not running as Administrator.
fn query_disk_size(path: &str) -> Option<u64> {
    let handle = open_handle(path, 0, FILE_ATTRIBUTE_NORMAL).ok()?;
    // DISK_GEOMETRY_EX: a 24-byte DISK_GEOMETRY, then the size as an i64.
    let mut buffer = [0u64; 8];
    let mut returned = 0u32;
    // SAFETY: the buffer is sized as passed.
    let result = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_DISK_GET_DRIVE_GEOMETRY_EX,
            None,
            0,
            Some(buffer.as_mut_ptr().cast()),
            std::mem::size_of_val(&buffer) as u32,
            Some(&mut returned),
            None,
        )
    };
    close_handle(handle);
    result.ok()?;
    (returned >= 32)
        .then(|| u64::try_from(buffer[3] as i64).ok())
        .flatten()
        .filter(|size| *size > 0)
}

/// The disks the system volume (`%SystemDrive%`) sits on, from its volume
/// disk extents. `None` when that cannot be told.
fn system_disk_numbers() -> Option<Vec<u32>> {
    let system_drive = std::env::var("SystemDrive")
        .ok()
        .filter(|drive| !drive.trim().is_empty())?;
    let disks = volume_disk_numbers(&format!(r"\\.\{}", system_drive.trim()));
    (!disks.is_empty()).then_some(disks)
}

fn scan_physical_devices(limit: u32) -> Vec<PhysicalDevice> {
    (0..limit).filter_map(probe_physical_device).collect()
}

fn probe_physical_device(index: u32) -> Option<PhysicalDevice> {
    let path = format!(r"\\.\PhysicalDrive{index}");

    match open_handle(&path, FILE_GENERIC_READ.0, FILE_ATTRIBUTE_NORMAL) {
        Ok(handle) => {
            let size_bytes = query_device_length(handle);
            close_handle(handle);
            Some(PhysicalDevice::found_without_metadata(
                index,
                path,
                size_bytes,
                DeviceAccess::Readable,
                None,
            ))
        }
        Err(read_error) => match open_handle(&path, 0, FILE_ATTRIBUTE_NORMAL) {
            Ok(handle) => {
                close_handle(handle);
                Some(PhysicalDevice::found_without_metadata(
                    index,
                    path,
                    None,
                    DeviceAccess::MetadataOnly,
                    Some(format!("read access unavailable: {read_error}")),
                ))
            }
            Err(_) => None,
        },
    }
}

fn apply_metadata(device: &mut PhysicalDevice, metadata: &super::disk_metadata::DiskMetadata) {
    device.size_bytes = device.size_bytes.or(metadata.size_bytes);
    device.model = metadata.model.clone();
    device.interface_type = metadata.interface_type.clone();
    device.media_type = metadata.media_type.clone();
    device.pnp_device_id = metadata.pnp_device_id.clone();
    device.serial_number = metadata.serial_number.clone();
    device.contains_system_volume = metadata.contains_system_volume;
}

fn open_handle(
    path: &str,
    desired_access: u32,
    flags: FILE_FLAGS_AND_ATTRIBUTES,
) -> windows::core::Result<HANDLE> {
    let path_utf16: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();

    unsafe {
        CreateFileW(
            PCWSTR(path_utf16.as_ptr()),
            desired_access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            flags,
            None,
        )
    }
}

fn query_device_length(handle: HANDLE) -> Option<u64> {
    let mut length = GET_LENGTH_INFORMATION::default();
    let mut bytes_returned = 0u32;

    let result = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_DISK_GET_LENGTH_INFO,
            None,
            0,
            Some((&mut length as *mut GET_LENGTH_INFORMATION).cast()),
            std::mem::size_of::<GET_LENGTH_INFORMATION>() as u32,
            Some(&mut bytes_returned),
            None,
        )
    };

    result.ok()?;
    u64::try_from(length.Length).ok()
}

fn close_handle(handle: HANDLE) {
    if !handle.is_invalid() {
        unsafe {
            let _ = CloseHandle(handle);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        close_handle, is_whole_disk, open_handle, parse_disk_extent_numbers, volume_disk_numbers,
        volumes_on_disk, wide_to_string, BlockDevice, WindowsBlockDevice, DISK_EXTENTS_HEADER_SIZE,
        DISK_EXTENT_SIZE, MAX_VOLUME_NAME_CHARS,
    };
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{
        GetVolumeNameForVolumeMountPointW, FILE_ATTRIBUTE_NORMAL, FILE_DEVICE_CD_ROM,
        FILE_DEVICE_DISK,
    };
    use windows::Win32::System::Ioctl::{IOCTL_STORAGE_GET_DEVICE_NUMBER, STORAGE_DEVICE_NUMBER};
    use windows::Win32::System::IO::DeviceIoControl;

    #[test]
    fn accepts_only_whole_disks() {
        let disk = |device_type: u32, partition_number: u32| STORAGE_DEVICE_NUMBER {
            DeviceType: device_type,
            DeviceNumber: 2,
            PartitionNumber: partition_number,
        };

        assert!(is_whole_disk(&disk(FILE_DEVICE_DISK.0, 0)));
        assert!(!is_whole_disk(&disk(FILE_DEVICE_DISK.0, 1)));
        assert!(!is_whole_disk(&disk(FILE_DEVICE_CD_ROM.0, 0)));
    }

    #[test]
    fn physical_drive_zero_reports_itself_as_a_whole_disk() {
        let handle = open_handle(r"\\.\PhysicalDrive0", 0, FILE_ATTRIBUTE_NORMAL).unwrap();
        let mut device_number = STORAGE_DEVICE_NUMBER::default();
        let mut bytes_returned = 0u32;
        let result = unsafe {
            DeviceIoControl(
                handle,
                IOCTL_STORAGE_GET_DEVICE_NUMBER,
                None,
                0,
                Some((&mut device_number as *mut STORAGE_DEVICE_NUMBER).cast()),
                std::mem::size_of::<STORAGE_DEVICE_NUMBER>() as u32,
                Some(&mut bytes_returned),
                None,
            )
        };
        close_handle(handle);

        result.unwrap();
        assert!(is_whole_disk(&device_number));
        assert_eq!(device_number.DeviceNumber, 0);
    }

    #[test]
    fn parses_disk_numbers_from_volume_extents() {
        let mut bytes = vec![0u8; DISK_EXTENTS_HEADER_SIZE + 2 * DISK_EXTENT_SIZE];
        bytes[0..4].copy_from_slice(&2u32.to_le_bytes());
        bytes[8..12].copy_from_slice(&3u32.to_le_bytes());
        bytes[32..36].copy_from_slice(&5u32.to_le_bytes());

        assert_eq!(parse_disk_extent_numbers(&bytes), vec![3, 5]);
    }

    #[test]
    fn ignores_extents_missing_from_a_short_buffer() {
        let mut bytes = vec![0u8; DISK_EXTENTS_HEADER_SIZE + DISK_EXTENT_SIZE];
        bytes[0..4].copy_from_slice(&4u32.to_le_bytes());
        bytes[8..12].copy_from_slice(&1u32.to_le_bytes());

        assert_eq!(parse_disk_extent_numbers(&bytes), vec![1]);
        assert!(parse_disk_extent_numbers(&[]).is_empty());
    }

    #[test]
    fn finds_the_system_volume_on_its_disk() {
        let system_drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".to_string());
        let system_disks = volume_disk_numbers(&format!(r"\\.\{system_drive}"));
        assert!(!system_disks.is_empty(), "system volume reported no disks");

        let mount_point: Vec<u16> = format!("{system_drive}\\")
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let mut name = [0u16; MAX_VOLUME_NAME_CHARS];
        unsafe { GetVolumeNameForVolumeMountPointW(PCWSTR(mount_point.as_ptr()), &mut name) }
            .unwrap();
        let system_volume = wide_to_string(&name);

        let volumes = volumes_on_disk(system_disks[0]).unwrap();

        assert!(
            volumes.contains(&system_volume),
            "{system_volume} not among {volumes:?}"
        );
    }

    #[test]
    fn lists_the_system_disk_with_its_details_and_as_holding_the_system_volume() {
        let system_drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".to_string());
        let system_disks = volume_disk_numbers(&format!(r"\\.\{system_drive}"));
        let devices = super::list_physical_devices();
        let system = devices
            .iter()
            .find(|device| device.index == system_disks[0])
            .expect("the system disk is listed");

        assert!(system.contains_system_volume);
        assert!(system.media_type.is_some(), "{system:?}");
        assert!(system.interface_type.is_some(), "{system:?}");
        assert!(system.model.is_some(), "{system:?}");
        assert!(system.size_bytes.is_some(), "{system:?}");
        assert!(
            !system.is_likely_removable_target() || system.contains_system_volume,
            "the system disk is never a target"
        );
        // Only the system volume's disks are marked.
        for device in &devices {
            assert_eq!(
                device.contains_system_volume,
                system_disks.contains(&device.index),
                "{device:?}"
            );
        }
    }

    #[test]
    fn refuses_to_open_something_that_is_not_a_disk() {
        let path =
            std::env::temp_dir().join(format!("osflux-not-a-disk-{}.bin", std::process::id()));
        std::fs::write(&path, b"not a disk").unwrap();

        let result = WindowsBlockDevice::open(&path.to_string_lossy());
        let _ = std::fs::remove_file(&path);

        let error = result
            .err()
            .expect("a regular file must not open as a disk")
            .to_string();
        assert!(
            error.contains("not a whole physical disk")
                || error.contains("could not read the disk number"),
            "{error}"
        );
    }
}
