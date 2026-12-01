//! Checks a drive against an image without writing anything: is what is on
//! the drive exactly what writing the image would have put there?
//!
//! Raw disk images and hybrid ISOs are written byte for byte, so the drive's
//! first bytes are compared with the image byte for byte. Windows installer
//! ISOs are not copied but turned into a FAT32 drive, which cannot be
//! generated again identically afterwards; they are checked file by file,
//! which comes in its own change. Until then they are refused with a
//! [`VerifyError::NotYetSupported`] that says so.
//!
//! The drive is opened for reading only, through the platform, so its
//! volumes stay usable and nothing on it changes.

use std::fmt;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::Instant;

use osflux_core::device::{list_physical_devices, open_read_only, DeviceError, DeviceRead};
use sha2::{Digest, Sha256};

use crate::chunk_plan::DEFAULT_CHUNK_SIZE_BYTES;
use crate::image_io::ImageRead;
use crate::image_plan::{plan_image, ImagePlanError, ImageWriteStrategy};
use crate::json::{optional_number_json, optional_string_json, string_json};
use crate::raw_write::{CancelToken, RawWritePhase, RawWriteProgress};

/// How a drive was compared with the image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifyMethod {
    /// The drive's first bytes against the image, byte for byte.
    ByteForByte,
}

impl VerifyMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ByteForByte => "byte-for-byte",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyReport {
    pub image_path: String,
    pub target_index: u32,
    pub target_path: String,
    pub method: VerifyMethod,
    pub image_bytes: u64,
    /// Bytes compared before the result was known: all of the image when it
    /// matches, up to the first difference when it does not.
    pub bytes_compared: u64,
    /// True when every byte of the image is on the drive.
    pub matches: bool,
    /// Where the drive first differs from the image.
    pub first_difference: Option<u64>,
    /// SHA-256 of the image, in lowercase hex, when all of it was read.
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
                "  \"matches\": {},\n",
                "  \"firstDifference\": {},\n",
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
            self.matches,
            optional_number_json(self.first_difference),
            optional_string_json(self.image_sha256.as_deref()),
            self.millis,
        )
    }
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
    /// A kind of image whose check is not built yet.
    NotYetSupported { reason: &'static str },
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
            Self::NotYetSupported { reason } => formatter.write_str(reason),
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
/// neither. A drive that differs is a report with `matches: false`, not an
/// error; errors mean the comparison could not be made.
pub fn verify_drive_against_image(
    image_path: impl AsRef<Path>,
    target_index: u32,
    cancel: &CancelToken,
    on_progress: impl FnMut(RawWriteProgress),
) -> Result<VerifyReport, VerifyError> {
    let image_path = image_path.as_ref();
    let plan = plan_image(image_path).map_err(VerifyError::Plan)?;
    match plan.write_strategy {
        ImageWriteStrategy::RawBlockWrite | ImageWriteStrategy::HybridIsoRawWrite => {}
        ImageWriteStrategy::IsoFileSystemBootSetup => {
            return Err(VerifyError::NotYetSupported {
                reason: "checking a Windows installer stick against its ISO is not available yet; OSflux already reads every byte back while it writes one",
            })
        }
        ImageWriteStrategy::IsoNeedsDeeperInspection | ImageWriteStrategy::Unknown => {
            return Err(VerifyError::NotVerifiable {
                reason: plan.status_reason,
            })
        }
    }

    let target = list_physical_devices()
        .into_iter()
        .find(|device| device.index == target_index)
        .ok_or(VerifyError::DriveNotFound {
            index: target_index,
        })?;
    let drive = open_read_only(&target.path).map_err(VerifyError::Device)?;

    let started = Instant::now();
    let outcome = compare_drive_with_image(
        image_path,
        &*drive,
        DEFAULT_CHUNK_SIZE_BYTES as usize,
        cancel,
        on_progress,
    )?;
    Ok(VerifyReport {
        image_path: image_path.display().to_string(),
        target_index,
        target_path: target.path,
        method: VerifyMethod::ByteForByte,
        image_bytes: outcome.image_bytes,
        bytes_compared: outcome.bytes_compared,
        matches: outcome.first_difference.is_none(),
        first_difference: outcome.first_difference,
        image_sha256: outcome.image_sha256,
        millis: started.elapsed().as_millis() as u64,
    })
}

/// What [`compare_drive_with_image`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Comparison {
    pub image_bytes: u64,
    pub bytes_compared: u64,
    pub first_difference: Option<u64>,
    pub image_sha256: Option<String>,
}

/// Compares the start of an open drive with the image, byte for byte, in
/// chunks of `chunk_bytes`, and stops at the first difference. The drive is
/// read in whole sectors; only the image's own bytes are compared.
pub fn compare_drive_with_image<R: DeviceRead + ?Sized>(
    image_path: &Path,
    drive: &R,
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
    let progress = |done| RawWriteProgress {
        phase: RawWritePhase::Verifying,
        completed_bytes: done,
        total_bytes: image_bytes,
    };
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
        if let Some(position) = image_buffer[..length]
            .iter()
            .zip(&drive_buffer[..length])
            .position(|(image, drive)| image != drive)
        {
            let first_difference = offset + position as u64;
            on_progress(progress(first_difference));
            return Ok(Comparison {
                image_bytes,
                bytes_compared: first_difference,
                first_difference: Some(first_difference),
                image_sha256: None,
            });
        }
        hash.update(&image_buffer[..length]);
        offset += length as u64;
        on_progress(progress(offset));
    }

    Ok(Comparison {
        image_bytes,
        bytes_compared: image_bytes,
        first_difference: None,
        image_sha256: Some(
            hash.finalize()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect(),
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::{compare_drive_with_image, VerifyError, VerifyMethod, VerifyReport};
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

        assert_eq!(found.first_difference, None);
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

    #[test]
    fn the_report_reads_as_json() {
        let report = VerifyReport {
            image_path: r"D:\Images\ubuntu.iso".to_string(),
            target_index: 2,
            target_path: r"\\.\PhysicalDrive2".to_string(),
            method: VerifyMethod::ByteForByte,
            image_bytes: 10,
            bytes_compared: 4,
            matches: false,
            first_difference: Some(4),
            image_sha256: None,
            millis: 7,
        };
        let json = report.to_json_pretty();

        assert!(
            json.contains("\"imagePath\": \"D:\\\\Images\\\\ubuntu.iso\""),
            "{json}"
        );
        assert!(json.contains("\"method\": \"byte-for-byte\""));
        assert!(json.contains("\"matches\": false"));
        assert!(json.contains("\"firstDifference\": 4"));
        assert!(json.contains("\"imageSha256\": null"));
    }
}
