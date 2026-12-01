//! Checks a drive against an image without writing anything: is what is on
//! the drive exactly what writing the image would have put there?
//!
//! - Raw disk images and hybrid ISOs are written byte for byte, so the
//!   drive's first bytes are compared with the image, byte for byte.
//! - Windows installer ISOs are turned into a FAT32 drive, whose disk
//!   signature and volume ID are made up at write time, so the drive cannot
//!   be generated again identically. Instead the boot code, every folder and
//!   every byte of every file are compared with what the write puts there,
//!   split `install.wim` parts included. Only the answer file is left out,
//!   because it comes from Windows Setup options that are not known later;
//!   the report says so.
//!
//! The drive is opened for reading only, through the platform, so its
//! volumes stay usable and nothing on it changes. A drive that differs is a
//! report saying where, not an error.

use std::collections::HashMap;
use std::fmt;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::Instant;

use osflux_core::device::{list_physical_devices, open_read_only, DeviceError, DeviceRead};
use sha2::{Digest, Sha256};

use crate::answer_file::ANSWER_FILE_NAME;
use crate::chunk_plan::DEFAULT_CHUNK_SIZE_BYTES;
use crate::fat32::BootCode;
use crate::fat_reader::FatVolume;
use crate::file_copy::{CopyLimits, ExpectedStick, FileCopyError};
use crate::image_io::ImageRead;
use crate::image_plan::{plan_image, ImagePlanError, ImageWriteStrategy};
use crate::json::{escape_json_string, optional_number_json, optional_string_json, string_json};
use crate::raw_write::{CancelToken, RawWritePhase, RawWriteProgress};

/// What Windows adds to a FAT32 drive once it is plugged in; not part of
/// what OSflux wrote, and not a difference.
const SYSTEM_VOLUME_INFORMATION: &str = "System Volume Information";

/// How a drive was compared with the image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifyMethod {
    /// The drive's first bytes against the image, byte for byte: raw disk
    /// images and hybrid ISOs.
    ByteForByte,
    /// The boot code and every folder and file against what writing the
    /// ISO puts on the stick: Windows installer ISOs.
    FileByFile,
}

impl VerifyMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ByteForByte => "byte-for-byte",
            Self::FileByFile => "file-by-file",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyReport {
    pub image_path: String,
    pub target_index: u32,
    pub target_path: String,
    pub method: VerifyMethod,
    /// Bytes the check covers: the image's for a byte-for-byte check, the
    /// files' for a file-by-file one.
    pub image_bytes: u64,
    /// Bytes compared before the result was known.
    pub bytes_compared: u64,
    /// Files compared, for a file-by-file check.
    pub files_compared: Option<u64>,
    /// True when the drive holds exactly what the image would put there.
    pub matches: bool,
    /// What differs, in words, when something does.
    pub difference: Option<String>,
    /// For a byte-for-byte check, where the drive first differs.
    pub first_difference: Option<u64>,
    /// Files and folders on the drive that writing the image does not put
    /// there, such as something copied onto the stick later.
    pub extra_files: Vec<String>,
    /// Files on the drive that could not be compared, with why.
    pub not_compared: Vec<String>,
    /// SHA-256 of the image, in lowercase hex, when a byte-for-byte check
    /// read all of it.
    pub image_sha256: Option<String>,
    pub millis: u64,
}

impl VerifyReport {
    pub fn to_json_pretty(&self) -> String {
        format!(
            concat!(
                "{{\n",
                "  \"imagePath\": {},\n",
                "  \"targetIndex\": {},\n",
                "  \"targetPath\": {},\n",
                "  \"method\": {},\n",
                "  \"imageBytes\": {},\n",
                "  \"bytesCompared\": {},\n",
                "  \"filesCompared\": {},\n",
                "  \"matches\": {},\n",
                "  \"difference\": {},\n",
                "  \"firstDifference\": {},\n",
                "  \"extraFiles\": {},\n",
                "  \"notCompared\": {},\n",
                "  \"imageSha256\": {},\n",
                "  \"millis\": {}\n",
                "}}\n"
            ),
            string_json(&self.image_path),
            self.target_index,
            string_json(&self.target_path),
            string_json(self.method.as_str()),
            self.image_bytes,
            self.bytes_compared,
            optional_number_json(self.files_compared),
            self.matches,
            optional_string_json(self.difference.as_deref()),
            optional_number_json(self.first_difference),
            string_array_json(&self.extra_files),
            string_array_json(&self.not_compared),
            optional_string_json(self.image_sha256.as_deref()),
            self.millis,
        )
    }
}

fn string_array_json(values: &[String]) -> String {
    let items: Vec<String> = values
        .iter()
        .map(|value| format!("\"{}\"", escape_json_string(value)))
        .collect();
    format!("[{}]", items.join(", "))
}

#[derive(Debug)]
pub enum VerifyError {
    /// The image could not be planned or read.
    Plan(ImagePlanError),
    Image {
        path: PathBuf,
        source: std::io::Error,
    },
    /// OSflux would not write this image, so there is nothing to compare
    /// with: it needs deeper inspection or is blocked.
    NotVerifiable { reason: String },
    /// No drive at this index.
    DriveNotFound { index: u32 },
    /// The drive could not be opened or read: often because OSflux is not
    /// running as Administrator.
    Device(DeviceError),
    /// The drive is smaller than the image, so it cannot hold it.
    DriveTooSmall { drive_bytes: u64, image_bytes: u64 },
    Cancelled {
        completed_bytes: u64,
        total_bytes: u64,
    },
}

impl fmt::Display for VerifyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Plan(error) => write!(formatter, "{error}"),
            Self::Image { path, source } => {
                write!(formatter, "could not read {}: {source}", path.display())
            }
            Self::NotVerifiable { reason } => write!(
                formatter,
                "OSflux would not write this image ({reason}), so there is nothing to compare the drive with"
            ),
            Self::DriveNotFound { index } => write!(formatter, "there is no drive {index}"),
            Self::Device(error) => write!(formatter, "the drive could not be read: {error}"),
            Self::DriveTooSmall {
                drive_bytes,
                image_bytes,
            } => write!(
                formatter,
                "the drive holds {drive_bytes} bytes but the image is {image_bytes} bytes, so it cannot hold it"
            ),
            Self::Cancelled {
                completed_bytes,
                total_bytes,
            } => write!(
                formatter,
                "the check was cancelled after {completed_bytes} of {total_bytes} bytes"
            ),
        }
    }
}

impl std::error::Error for VerifyError {}

/// Compares drive `target_index` with the image, reading both, writing
/// neither. A drive that differs is a report with `matches: false`; errors
/// mean the comparison could not be made.
pub fn verify_drive_against_image(
    image_path: impl AsRef<Path>,
    target_index: u32,
    cancel: &CancelToken,
    on_progress: impl FnMut(RawWriteProgress),
) -> Result<VerifyReport, VerifyError> {
    let image_path = image_path.as_ref();
    let plan = plan_image(image_path).map_err(VerifyError::Plan)?;
    let method = match plan.write_strategy {
        ImageWriteStrategy::RawBlockWrite | ImageWriteStrategy::HybridIsoRawWrite => {
            VerifyMethod::ByteForByte
        }
        ImageWriteStrategy::IsoFileSystemBootSetup => VerifyMethod::FileByFile,
        ImageWriteStrategy::IsoNeedsDeeperInspection | ImageWriteStrategy::Unknown => {
            return Err(VerifyError::NotVerifiable {
                reason: plan.status_reason,
            })
        }
    };

    let target = list_physical_devices()
        .into_iter()
        .find(|device| device.index == target_index)
        .ok_or(VerifyError::DriveNotFound {
            index: target_index,
        })?;
    let drive = open_read_only(&target.path).map_err(VerifyError::Device)?;

    let started = Instant::now();
    let chunk = DEFAULT_CHUNK_SIZE_BYTES as usize;
    let outcome = match method {
        VerifyMethod::ByteForByte => {
            compare_drive_with_image(image_path, &*drive, chunk, cancel, on_progress)?
        }
        VerifyMethod::FileByFile => {
            let image_error = |source| VerifyError::Image {
                path: image_path.to_path_buf(),
                source,
            };
            let iso = File::open(image_path).map_err(image_error)?;
            compare_stick_with_iso(
                iso,
                &CopyLimits::default(),
                &*drive,
                chunk,
                cancel,
                on_progress,
            )?
        }
    };
    Ok(VerifyReport {
        image_path: image_path.display().to_string(),
        target_index,
        target_path: target.path,
        method,
        image_bytes: outcome.image_bytes,
        bytes_compared: outcome.bytes_compared,
        files_compared: outcome.files_compared,
        matches: outcome.difference.is_none(),
        difference: outcome.difference,
        first_difference: outcome.first_difference,
        extra_files: outcome.extra_files,
        not_compared: outcome.not_compared,
        image_sha256: outcome.image_sha256,
        millis: started.elapsed().as_millis() as u64,
    })
}

/// What a comparison found.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Comparison {
    pub image_bytes: u64,
    pub bytes_compared: u64,
    pub files_compared: Option<u64>,
    pub difference: Option<String>,
    pub first_difference: Option<u64>,
    pub extra_files: Vec<String>,
    pub not_compared: Vec<String>,
    pub image_sha256: Option<String>,
}

/// Compares the start of an open drive with the image, byte for byte, in
/// chunks of `chunk_bytes`, and stops at the first difference. The drive is
/// read in whole sectors; only the image's own bytes are compared.
pub fn compare_drive_with_image(
    image_path: &Path,
    drive: &dyn DeviceRead,
    chunk_bytes: usize,
    cancel: &CancelToken,
    mut on_progress: impl FnMut(RawWriteProgress),
) -> Result<Comparison, VerifyError> {
    let image_error = |source| VerifyError::Image {
        path: image_path.to_path_buf(),
        source,
    };
    let image = File::open(image_path).map_err(image_error)?;
    let image_bytes = image.metadata().map_err(image_error)?.len();
    let drive_bytes = drive.size_bytes().map_err(VerifyError::Device)?;
    if drive_bytes < image_bytes {
        return Err(VerifyError::DriveTooSmall {
            drive_bytes,
            image_bytes,
        });
    }
    let sector = u64::from(drive.sector_size_bytes().map_err(VerifyError::Device)?).max(1);
    let chunk = (chunk_bytes as u64 / sector).max(1) * sector;

    let mut hash = Sha256::new();
    let mut image_buffer = vec![0u8; chunk as usize];
    let mut drive_buffer = vec![0u8; chunk as usize];
    let progress = |done| verifying(done, image_bytes);
    on_progress(progress(0));

    let mut offset = 0u64;
    while offset < image_bytes {
        if cancel.is_cancelled() {
            return Err(VerifyError::Cancelled {
                completed_bytes: offset,
                total_bytes: image_bytes,
            });
        }
        let length = chunk.min(image_bytes - offset) as usize;
        // The image's last chunk is usually not whole sectors; the drive is
        // still read in whole sectors, without running past its end.
        let drive_length = ((length as u64).div_ceil(sector) * sector).min(drive_bytes - offset);
        image
            .read_image_at(offset, &mut image_buffer[..length])
            .map_err(image_error)?;
        drive
            .read_exact_at(offset, &mut drive_buffer[..drive_length as usize])
            .map_err(VerifyError::Device)?;
        if let Some(position) = first_difference(&image_buffer[..length], &drive_buffer[..length]) {
            let at = offset + position as u64;
            on_progress(progress(at));
            return Ok(Comparison {
                image_bytes,
                bytes_compared: at,
                difference: Some(format!("the drive differs from the image at byte {at}")),
                first_difference: Some(at),
                ..Comparison::default()
            });
        }
        hash.update(&image_buffer[..length]);
        offset += length as u64;
        on_progress(progress(offset));
    }

    Ok(Comparison {
        image_bytes,
        bytes_compared: image_bytes,
        image_sha256: Some(
            hash.finalize()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect(),
        ),
        ..Comparison::default()
    })
}

/// Compares a stick with what writing the Windows installer ISO `iso` puts
/// on it: the boot code in the MBR and the FAT32 boot sector, every folder,
/// and every file's size and bytes, read through the FAT32 volume. Stops at
/// the first difference. Extra files are listed; Windows' own `System Volume
/// Information` folder is ignored, and the answer file is listed as not
/// compared.
pub(crate) fn compare_stick_with_iso<R: ImageRead>(
    iso: R,
    limits: &CopyLimits,
    drive: &dyn DeviceRead,
    chunk_bytes: usize,
    cancel: &CancelToken,
    mut on_progress: impl FnMut(RawWriteProgress),
) -> Result<Comparison, VerifyError> {
    let expected = ExpectedStick::build(iso, limits).map_err(|error| match error {
        FileCopyError::Image(source) => VerifyError::Image {
            path: PathBuf::from("the ISO"),
            source,
        },
        other => VerifyError::NotVerifiable {
            reason: other.to_string(),
        },
    })?;
    let (folders, files) = expected.contents();
    let total: u64 = files.iter().map(|file| file.size_bytes).sum();
    let mut found = Comparison {
        image_bytes: total,
        files_compared: Some(0),
        ..Comparison::default()
    };
    on_progress(verifying(0, total));

    let differs = |mut found: Comparison, difference: String| {
        found.difference = Some(difference);
        Ok(found)
    };

    let volume = match FatVolume::open(drive) {
        Ok(volume) => volume,
        Err(reason) => return differs(found, reason),
    };

    // The boot code, which decides how a PC starts from the stick.
    let boot_code = BootCode::UefiOnly;
    let mbr = volume.read_raw(0, 440).map_err(device_error)?;
    if mbr != boot_code.mbr_code_area() {
        return differs(
            found,
            "the boot code in the drive's MBR differs".to_string(),
        );
    }
    let start = volume.partition_start() + BootCode::BOOT_SECTOR_CODE_START as u64;
    let expected_code = boot_code.boot_sector_code_area();
    let code = volume
        .read_raw(start, expected_code.len())
        .map_err(device_error)?;
    if code != expected_code {
        return differs(
            found,
            "the boot code in the FAT32 volume's boot sector differs".to_string(),
        );
    }

    let nodes = match volume.walk() {
        Ok(nodes) => nodes,
        Err(reason) => return differs(found, reason),
    };
    // FAT32 names are not case-sensitive.
    let on_drive: HashMap<String, &crate::fat_reader::FatNode> = nodes
        .iter()
        .map(|node| (node.path.to_lowercase(), node))
        .collect();

    // Extras first, so they are reported even when a file differs.
    let expected_paths: std::collections::HashSet<String> = folders
        .iter()
        .chain(files.iter().map(|file| &file.path))
        .map(|path| path.to_lowercase())
        .collect();
    let ignored = SYSTEM_VOLUME_INFORMATION.to_lowercase();
    for node in &nodes {
        let lower = node.path.to_lowercase();
        if expected_paths.contains(&lower)
            || lower == ignored
            || lower.starts_with(&format!("{ignored}/"))
        {
            continue;
        }
        if lower == ANSWER_FILE_NAME && !node.is_folder {
            found.not_compared.push(format!(
                "{} (written from the Windows Setup options chosen when the stick was written)",
                node.path
            ));
        } else {
            found.extra_files.push(format!(
                "{}{}",
                node.path,
                if node.is_folder { "/" } else { "" }
            ));
        }
    }

    for folder in &folders {
        match on_drive.get(&folder.to_lowercase()) {
            Some(node) if node.is_folder => {}
            Some(_) => return differs(found, format!("{folder} is a file, not a folder")),
            None => return differs(found, format!("the folder {folder} is missing")),
        }
    }

    let mut expected_buffer = vec![0u8; chunk_bytes.max(1)];
    let mut drive_buffer = vec![0u8; chunk_bytes.max(1)];
    for file in &files {
        let node = match on_drive.get(&file.path.to_lowercase()) {
            Some(node) if !node.is_folder => *node,
            Some(_) => return differs(found, format!("{} is a folder, not a file", file.path)),
            None => return differs(found, format!("the file {} is missing", file.path)),
        };
        if node.size_bytes != file.size_bytes {
            return differs(
                found,
                format!(
                    "{} holds {} bytes but should hold {}",
                    file.path, node.size_bytes, file.size_bytes
                ),
            );
        }
        let chain = match volume.file_chain(node) {
            Ok(chain) => chain,
            Err(reason) => return differs(found, reason),
        };
        let mut offset = 0u64;
        while offset < file.size_bytes {
            if cancel.is_cancelled() {
                return Err(VerifyError::Cancelled {
                    completed_bytes: found.bytes_compared,
                    total_bytes: total,
                });
            }
            let length = (expected_buffer.len() as u64).min(file.size_bytes - offset) as usize;
            expected
                .read(file, offset, &mut expected_buffer[..length])
                .map_err(|source| VerifyError::Image {
                    path: PathBuf::from(&file.path),
                    source,
                })?;
            volume
                .read_file(node, &chain, offset, &mut drive_buffer[..length])
                .map_err(device_error)?;
            if let Some(position) =
                first_difference(&expected_buffer[..length], &drive_buffer[..length])
            {
                let at = offset + position as u64;
                found.bytes_compared += position as u64;
                return differs(found, format!("{} differs at byte {at}", file.path));
            }
            offset += length as u64;
            found.bytes_compared += length as u64;
            on_progress(verifying(found.bytes_compared, total));
        }
        found.files_compared = found.files_compared.map(|count| count + 1);
    }
    on_progress(verifying(total, total));
    Ok(found)
}

fn verifying(done: u64, total: u64) -> RawWriteProgress {
    RawWriteProgress {
        phase: RawWritePhase::Verifying,
        completed_bytes: done,
        total_bytes: total,
    }
}

fn first_difference(expected: &[u8], actual: &[u8]) -> Option<usize> {
    expected
        .iter()
        .zip(actual)
        .position(|(expected, actual)| expected != actual)
}

fn device_error(reason: String) -> VerifyError {
    VerifyError::Device(DeviceError::Io {
        operation: "reading the drive",
        message: reason,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        compare_drive_with_image, compare_stick_with_iso, VerifyError, VerifyMethod, VerifyReport,
    };
    use crate::answer_file::SetupOptions;
    use crate::file_copy::{lay_out_with_limits, prepare_with_limits, CopyLimits, LayoutRequest};
    use crate::raw_write::{CancelToken, RawWritePhase};
    use crate::test_support::SparseDrive;
    use std::fs;
    use std::path::PathBuf;

    const MIB: u64 = 1024 * 1024;

    fn temp_image(bytes: &[u8]) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "osflux-verify-{}-{}.img",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::write(&path, bytes).unwrap();
        path
    }

    /// An image whose length is not a whole number of sectors, as most are.
    fn image_bytes() -> Vec<u8> {
        (0..(2 * MIB as usize + 1000))
            .map(|index| (index % 251) as u8)
            .collect()
    }

    #[test]
    fn a_drive_holding_the_image_matches() {
        let image = image_bytes();
        let path = temp_image(&image);
        let drive = SparseDrive::empty(8 * MIB, 0xEE);
        drive.write(0, &image);
        let mut phases = Vec::new();

        let found =
            compare_drive_with_image(&path, &drive, MIB as usize, &CancelToken::new(), |p| {
                phases.push((p.phase, p.completed_bytes))
            })
            .unwrap();
        let _ = fs::remove_file(&path);

        assert_eq!(found.difference, None);
        assert_eq!(found.bytes_compared, image.len() as u64);
        assert_eq!(found.image_sha256.as_deref().map(str::len), Some(64));
        assert!(phases
            .iter()
            .all(|(phase, _)| *phase == RawWritePhase::Verifying));
        assert_eq!(
            phases.last(),
            Some(&(RawWritePhase::Verifying, image.len() as u64))
        );
    }

    #[test]
    fn reports_where_the_drive_first_differs() {
        let image = image_bytes();
        let path = temp_image(&image);
        let drive = SparseDrive::empty(8 * MIB, 0);
        drive.write(0, &image);
        // One byte changed in the second chunk.
        let at = MIB as usize + 12_345;
        drive.write(at as u64, &[image[at] ^ 0xFF]);

        let found =
            compare_drive_with_image(&path, &drive, MIB as usize, &CancelToken::new(), |_| {})
                .unwrap();
        let _ = fs::remove_file(&path);

        assert_eq!(found.first_difference, Some(at as u64));
        assert_eq!(found.bytes_compared, at as u64);
        assert_eq!(
            found.difference.as_deref(),
            Some(format!("the drive differs from the image at byte {at}").as_str())
        );
        assert_eq!(found.image_sha256, None, "not all of the image was read");
    }

    #[test]
    fn a_difference_in_the_last_partial_sector_counts() {
        let image = image_bytes();
        let path = temp_image(&image);
        let drive = SparseDrive::empty(8 * MIB, 0);
        let mut changed = image.clone();
        let last = changed.len() - 1;
        changed[last] ^= 0x01;
        drive.write(0, &changed);

        let found =
            compare_drive_with_image(&path, &drive, MIB as usize, &CancelToken::new(), |_| {})
                .unwrap();
        let _ = fs::remove_file(&path);

        assert_eq!(found.first_difference, Some(last as u64));
    }

    #[test]
    fn a_drive_smaller_than_the_image_is_refused() {
        let image = image_bytes();
        let path = temp_image(&image);
        let drive = SparseDrive::empty(MIB, 0);

        let error =
            compare_drive_with_image(&path, &drive, MIB as usize, &CancelToken::new(), |_| {})
                .unwrap_err();
        let _ = fs::remove_file(&path);

        assert!(
            matches!(error, VerifyError::DriveTooSmall { .. }),
            "{error}"
        );
    }

    #[test]
    fn a_cancelled_check_stops() {
        let image = image_bytes();
        let path = temp_image(&image);
        let drive = SparseDrive::empty(8 * MIB, 0);
        drive.write(0, &image);
        let cancel = CancelToken::new();
        let token = cancel.clone();

        let error = compare_drive_with_image(&path, &drive, MIB as usize, &cancel, |p| {
            if p.completed_bytes >= MIB {
                token.cancel();
            }
        })
        .unwrap_err();
        let _ = fs::remove_file(&path);

        assert!(
            matches!(error, VerifyError::Cancelled { completed_bytes, .. } if completed_bytes == MIB),
            "{error}"
        );
    }

    // ---- Windows installer sticks, from the fixture ISOs ----

    fn with_wim() -> SparseDrive {
        SparseDrive::from_fixture(include_str!(
            "../tests/fixtures/wims/windows-with-wim-udf.sparse"
        ))
    }

    /// Small limits so the fixture's 11 KB install.wim splits into parts,
    /// as a real one over 4 GiB does.
    fn small_limits() -> CopyLimits {
        CopyLimits {
            max_file_bytes: 8 * 1024,
            part_bytes: 4 * 1024,
        }
    }

    /// A 64 MiB stick written from the ISO exactly as OSflux writes one.
    fn written_stick(iso: &SparseDrive, options: &SetupOptions) -> SparseDrive {
        let request = LayoutRequest {
            drive_bytes: 64 * MIB,
            sector_bytes: 512,
            session_id: "OSFLUX-SESSION-VERIFY",
            created_unix_seconds: 0,
            setup_options: options,
        };
        let layout = lay_out_with_limits(iso, request, &small_limits()).unwrap();
        let prepared = prepare_with_limits(iso, 64 * MIB, &layout, &small_limits()).unwrap();
        let mut bytes = vec![0u8; layout.image_bytes as usize];
        prepared.read_at(0, &mut bytes).unwrap();
        let drive = SparseDrive::empty(64 * MIB, 0);
        drive.write(0, &bytes);
        drive
    }

    fn check(iso: SparseDrive, drive: &SparseDrive) -> super::Comparison {
        compare_stick_with_iso(
            iso,
            &small_limits(),
            drive,
            4096,
            &CancelToken::new(),
            |_| {},
        )
        .unwrap()
    }

    /// Where `needle` sits on the drive, to change one byte of a file.
    fn find(drive: &SparseDrive, needle: &[u8]) -> u64 {
        let bytes = drive.read(0, 64 * MIB as usize);
        bytes
            .windows(needle.len())
            .position(|window| window == needle)
            .expect("the bytes are on the drive") as u64
    }

    #[test]
    fn a_freshly_written_windows_stick_matches_every_file() {
        let iso = with_wim();
        let drive = written_stick(&iso, &SetupOptions::default());

        let found = check(with_wim(), &drive);

        assert_eq!(found.difference, None, "{found:?}");
        assert!(found.files_compared.unwrap() > 3);
        assert_eq!(found.bytes_compared, found.image_bytes);
        assert!(found.extra_files.is_empty());
        assert!(found.not_compared.is_empty());
    }

    #[test]
    fn the_split_install_wim_parts_are_compared_too() {
        let iso = with_wim();
        let drive = written_stick(&iso, &SetupOptions::default());
        // Change one byte inside the second part, install2.swm: its WIM
        // header starts "MSWIM" like the first, so find the second copy.
        let bytes = drive.read(0, 64 * MIB as usize);
        let headers: Vec<usize> = bytes
            .windows(8)
            .enumerate()
            .filter(|(_, window)| window.starts_with(b"MSWIM\0\0\0"))
            .map(|(at, _)| at)
            .collect();
        assert!(headers.len() >= 2, "the parts are on the drive");
        let at = headers[1] as u64 + 200;
        let original = drive.read(at, 1)[0];
        drive.write(at, &[original ^ 0xFF]);

        let found = check(with_wim(), &drive);

        let difference = found.difference.expect("a difference");
        assert!(difference.contains(".swm differs at byte"), "{difference}");
    }

    #[test]
    fn a_changed_byte_in_a_file_is_found() {
        let iso = with_wim();
        let drive = written_stick(&iso, &SetupOptions::default());
        // setup.exe holds "setup"; its name is stored in capitals or as
        // UTF-16, so this finds its contents.
        let content = find(&drive, b"setup");
        drive.write(content + 3, b"X");

        let found = check(with_wim(), &drive);

        let difference = found.difference.expect("a difference");
        assert!(difference.contains("differs at byte 3"), "{difference}");
    }

    #[test]
    fn a_missing_file_is_found() {
        let iso = with_wim();
        let drive = written_stick(&iso, &SetupOptions::default());
        // Mark setup.exe's directory entry as deleted.
        let entry = find(&drive, b"SETUP   EXE");
        drive.write(entry, &[0xE5]);

        let found = check(with_wim(), &drive);

        assert_eq!(
            found.difference.as_deref(),
            Some("the file setup.exe is missing")
        );
    }

    #[test]
    fn changed_boot_code_is_found() {
        let iso = with_wim();
        let drive = written_stick(&iso, &SetupOptions::default());
        drive.write(10, &[0x90]);

        let found = check(with_wim(), &drive);

        assert_eq!(
            found.difference.as_deref(),
            Some("the boot code in the drive's MBR differs")
        );
    }

    #[test]
    fn the_answer_file_is_listed_as_not_compared() {
        let iso = with_wim();
        let options = SetupOptions {
            bypass_requirements: true,
            ..SetupOptions::default()
        };
        let drive = written_stick(&iso, &options);

        let found = check(with_wim(), &drive);

        assert_eq!(found.difference, None, "{found:?}");
        assert_eq!(found.not_compared.len(), 1);
        assert!(found.not_compared[0].starts_with("autounattend.xml"));
    }

    #[test]
    fn a_stick_that_is_not_fat32_differs() {
        let drive = SparseDrive::empty(64 * MIB, 0);

        let found = check(with_wim(), &drive);

        assert_eq!(
            found.difference.as_deref(),
            Some("the drive has no MBR partition table")
        );
    }

    #[test]
    fn the_report_reads_as_json() {
        let report = VerifyReport {
            image_path: r"D:\Images\Win11.iso".to_string(),
            target_index: 2,
            target_path: r"\\.\PhysicalDrive2".to_string(),
            method: VerifyMethod::FileByFile,
            image_bytes: 10,
            bytes_compared: 10,
            files_compared: Some(3),
            matches: true,
            difference: None,
            first_difference: None,
            extra_files: vec!["notes.txt".to_string()],
            not_compared: vec!["autounattend.xml (written from options)".to_string()],
            image_sha256: None,
            millis: 7,
        };
        let json = report.to_json_pretty();

        assert!(
            json.contains("\"imagePath\": \"D:\\\\Images\\\\Win11.iso\""),
            "{json}"
        );
        assert!(json.contains("\"method\": \"file-by-file\""));
        assert!(json.contains("\"filesCompared\": 3"));
        assert!(json.contains("\"matches\": true"));
        assert!(json.contains("\"difference\": null"));
        assert!(json.contains("\"extraFiles\": [\"notes.txt\"]"));
        assert!(json.contains("\"notCompared\": [\"autounattend.xml (written from options)\"]"));
    }
}
