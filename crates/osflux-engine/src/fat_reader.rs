//! Reads the FAT32 volume on a drive OSflux wrote from a Windows installer
//! ISO: every folder and file, and each file's bytes, following its cluster
//! chain. Nothing is written.
//!
//! It reads what OSflux writes (an MBR whose first partition is FAT32) and
//! what Windows may add to it afterwards, such as a `System Volume
//! Information` folder. Anything it cannot make sense of is an error with a
//! reason, never a guess.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use osflux_core::device::DeviceRead;

use crate::drive_contents::{
    format_short_name, u16_at, u32_at, FatBootSector, FilesystemKind, LongName,
};

const ENTRY_MASK: u32 = 0x0FFF_FFFF;
const END_OF_CHAIN: u32 = 0x0FFF_FFF8;
const BAD_CLUSTER: u32 = 0x0FFF_FFF7;
/// More entries than any Windows ISO's largest folder, by far.
const MAX_ENTRIES_PER_FOLDER: usize = 65_536;
/// Deeper than any Windows ISO's folders.
const MAX_DEPTH: usize = 32;

/// A folder or file on the volume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FatNode {
    /// Folders and name, separated by `/`, without a leading `/`.
    pub(crate) path: String,
    pub(crate) is_folder: bool,
    pub(crate) size_bytes: u64,
    first_cluster: u32,
}

pub(crate) struct FatVolume<'a> {
    drive: &'a dyn DeviceRead,
    sector: u64,
    drive_bytes: u64,
    partition_start: u64,
    boot: FatBootSector,
    fat_offset: u64,
    heap_offset: u64,
    cluster_bytes: u64,
    /// Sectors of the FAT already read, by sector number.
    fat_sectors: RefCell<HashMap<u64, Vec<u8>>>,
}

impl<'a> FatVolume<'a> {
    /// Finds the FAT32 volume in the drive's first MBR partition.
    pub(crate) fn open(drive: &'a dyn DeviceRead) -> Result<Self, String> {
        let drive_bytes = drive
            .size_bytes()
            .map_err(|error| format!("the drive size could not be read: {error}"))?;
        let sector = u64::from(
            drive
                .sector_size_bytes()
                .map_err(|error| format!("the sector size could not be read: {error}"))?,
        );
        if !matches!(sector, 512 | 4096) {
            return Err(format!(
                "the drive has {sector}-byte sectors, which OSflux does not write"
            ));
        }

        let mut mbr = vec![0u8; sector as usize];
        read_exact(drive, 0, &mut mbr)?;
        if mbr[510..512] != [0x55, 0xAA] {
            return Err("the drive has no MBR partition table".to_string());
        }
        let entry = &mbr[446..462];
        if !matches!(entry[4], 0x0B | 0x0C) {
            return Err(format!(
                "the drive's first partition has type 0x{:02X}, not FAT32",
                entry[4]
            ));
        }
        let partition_start = u64::from(u32_at(entry, 8)) * sector;
        let partition_bytes = u64::from(u32_at(entry, 12)) * sector;
        if partition_start == 0 || partition_start + partition_bytes > drive_bytes {
            return Err("the drive's first partition does not fit on the drive".to_string());
        }

        let mut boot_bytes = vec![0u8; sector as usize];
        read_exact(drive, partition_start, &mut boot_bytes)?;
        let boot = FatBootSector::parse(&boot_bytes)
            .filter(|boot| boot.kind == FilesystemKind::Fat32)
            .ok_or("the drive's first partition does not hold a FAT32 volume")?;
        if boot.bytes_per_sector != sector {
            return Err("the FAT32 volume's sector size differs from the drive's".to_string());
        }
        let cluster_bytes = boot.bytes_per_sector * boot.sectors_per_cluster;
        let fat_offset = partition_start + boot.reserved_sectors * boot.bytes_per_sector;
        let heap_offset = fat_offset + boot.fat_count * boot.fat_sectors * boot.bytes_per_sector;
        if boot.total_sectors * boot.bytes_per_sector > partition_bytes {
            return Err("the FAT32 volume is larger than its partition".to_string());
        }

        Ok(Self {
            drive,
            sector,
            drive_bytes,
            partition_start,
            boot,
            fat_offset,
            heap_offset,
            cluster_bytes,
            fat_sectors: RefCell::new(HashMap::new()),
        })
    }

    pub(crate) fn partition_start(&self) -> u64 {
        self.partition_start
    }

    /// The first `length` bytes at `offset` on the drive, read in whole
    /// sectors: the MBR, the boot sector.
    pub(crate) fn read_raw(&self, offset: u64, length: usize) -> Result<Vec<u8>, String> {
        let start = offset - offset % self.sector;
        let end = (offset + length as u64).div_ceil(self.sector) * self.sector;
        let mut bytes = vec![0u8; (end - start) as usize];
        read_exact(self.drive, start, &mut bytes)?;
        let skip = (offset - start) as usize;
        Ok(bytes[skip..skip + length].to_vec())
    }

    /// Every folder and file on the volume, folders before what they hold.
    /// The volume label entry is left out.
    pub(crate) fn walk(&self) -> Result<Vec<FatNode>, String> {
        let mut nodes = Vec::new();
        let mut visited = HashSet::new();
        self.walk_folder(self.boot.root_cluster, "", 0, &mut visited, &mut nodes)?;
        Ok(nodes)
    }

    fn walk_folder(
        &self,
        first_cluster: u32,
        prefix: &str,
        depth: usize,
        visited: &mut HashSet<u32>,
        nodes: &mut Vec<FatNode>,
    ) -> Result<(), String> {
        if depth > MAX_DEPTH {
            return Err(format!("the folders under {prefix} nest too deeply"));
        }
        if !visited.insert(first_cluster) {
            return Err(format!("the folder {prefix} is reached twice"));
        }
        let chain = self.cluster_chain(first_cluster, None)?;
        let mut folder = vec![0u8; chain.len() * self.cluster_bytes as usize];
        self.read_clusters(&chain, 0, &mut folder)?;

        let mut long_name = LongName::default();
        let mut seen = 0usize;
        for entry in folder.chunks_exact(32) {
            match entry[0] {
                0x00 => break,
                0xE5 => {
                    long_name = LongName::default();
                    continue;
                }
                _ => {}
            }
            seen += 1;
            if seen > MAX_ENTRIES_PER_FOLDER {
                return Err(format!("the folder {prefix} has too many entries"));
            }
            let attributes = entry[11];
            if attributes & 0x3F == 0x0F {
                long_name.add(entry);
                continue;
            }
            let short_name: [u8; 11] = entry[..11].try_into().expect("11 bytes");
            if attributes & 0x08 != 0 {
                // The volume label.
                long_name = LongName::default();
                continue;
            }
            if short_name == *b".          " || short_name == *b"..         " {
                long_name = LongName::default();
                continue;
            }
            let name = long_name
                .take(&short_name)
                .unwrap_or_else(|| format_short_name(&short_name, entry[12]));
            let cluster = (u32::from(u16_at(entry, 20)) << 16) | u32::from(u16_at(entry, 26));
            let path = format!("{prefix}{name}");
            let is_folder = attributes & 0x10 != 0;
            nodes.push(FatNode {
                path: path.clone(),
                is_folder,
                size_bytes: if is_folder {
                    0
                } else {
                    u64::from(u32_at(entry, 28))
                },
                first_cluster: cluster,
            });
            if is_folder {
                self.walk_folder(cluster, &format!("{path}/"), depth + 1, visited, nodes)?;
            }
        }
        Ok(())
    }

    /// Reads `buffer.len()` bytes of `file` from `offset`, which must lie
    /// within it. `chain` is the file's cluster chain, from
    /// [`FatVolume::file_chain`].
    pub(crate) fn read_file(
        &self,
        file: &FatNode,
        chain: &[u32],
        offset: u64,
        buffer: &mut [u8],
    ) -> Result<(), String> {
        if offset + buffer.len() as u64 > file.size_bytes {
            return Err(format!("read past the end of {}", file.path));
        }
        self.read_clusters(chain, offset, buffer)
    }

    /// The cluster chain of `file`, which must be exactly as long as its
    /// size needs.
    pub(crate) fn file_chain(&self, file: &FatNode) -> Result<Vec<u32>, String> {
        if file.size_bytes == 0 {
            return Ok(Vec::new());
        }
        let clusters = file.size_bytes.div_ceil(self.cluster_bytes) as usize;
        self.cluster_chain(file.first_cluster, Some(clusters))
            .map_err(|reason| format!("{}: {reason}", file.path))
    }

    /// Follows the chain from `first`. With `expected`, it must end after
    /// exactly that many clusters.
    fn cluster_chain(&self, first: u32, expected: Option<usize>) -> Result<Vec<u32>, String> {
        let last_cluster = self.boot.cluster_count + 1;
        let limit = expected.unwrap_or(last_cluster as usize);
        let mut chain = Vec::new();
        let mut seen = HashSet::new();
        let mut cluster = first;
        loop {
            if u64::from(cluster) < 2 || u64::from(cluster) > last_cluster {
                return Err(format!(
                    "the chain points to cluster {cluster}, outside the volume"
                ));
            }
            if !seen.insert(cluster) {
                return Err("the cluster chain loops back on itself".to_string());
            }
            chain.push(cluster);
            if chain.len() > limit {
                return Err("the cluster chain is longer than the file".to_string());
            }
            let next = self.fat_entry(cluster)?;
            if next >= END_OF_CHAIN {
                break;
            }
            if next == BAD_CLUSTER {
                return Err("the chain uses a cluster marked as bad".to_string());
            }
            cluster = next;
        }
        if let Some(expected) = expected {
            if chain.len() != expected {
                return Err(format!(
                    "the cluster chain holds {} clusters but the size needs {expected}",
                    chain.len()
                ));
            }
        }
        Ok(chain)
    }

    fn fat_entry(&self, cluster: u32) -> Result<u32, String> {
        let byte = u64::from(cluster) * 4;
        let sector_number = byte / self.sector;
        let within = (byte % self.sector) as usize;
        let mut cache = self.fat_sectors.borrow_mut();
        let bytes = match cache.entry(sector_number) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                let mut bytes = vec![0u8; self.sector as usize];
                read_exact(
                    self.drive,
                    self.fat_offset + sector_number * self.sector,
                    &mut bytes,
                )?;
                entry.insert(bytes)
            }
        };
        Ok(u32_at(bytes, within) & ENTRY_MASK)
    }

    /// Reads from the clusters of `chain`, as one run of bytes, from
    /// `offset`. Neighbouring clusters are read together.
    fn read_clusters(&self, chain: &[u32], offset: u64, buffer: &mut [u8]) -> Result<(), String> {
        let mut done = 0usize;
        while done < buffer.len() {
            let position = offset + done as u64;
            let index = (position / self.cluster_bytes) as usize;
            let within = position % self.cluster_bytes;
            // As many following clusters as are contiguous on the drive.
            let mut run = 1;
            while index + run < chain.len()
                && chain[index + run] == chain[index] + run as u32
                && (run as u64) * self.cluster_bytes - within < (buffer.len() - done) as u64
            {
                run += 1;
            }
            let start = self.heap_offset + u64::from(chain[index] - 2) * self.cluster_bytes;
            let available = run as u64 * self.cluster_bytes - within;
            let length = available.min((buffer.len() - done) as u64) as usize;
            let read_start = start + within;
            if read_start + length as u64 > self.drive_bytes {
                return Err("a file's clusters lie past the end of the drive".to_string());
            }
            // Raw drives read whole sectors; clusters start on one.
            let aligned_start = read_start - read_start % self.sector;
            let aligned_end = (read_start + length as u64).div_ceil(self.sector) * self.sector;
            if aligned_start == read_start && aligned_end == read_start + length as u64 {
                read_exact(self.drive, read_start, &mut buffer[done..done + length])?;
            } else {
                let mut bytes = vec![0u8; (aligned_end - aligned_start) as usize];
                read_exact(self.drive, aligned_start, &mut bytes)?;
                let skip = (read_start - aligned_start) as usize;
                buffer[done..done + length].copy_from_slice(&bytes[skip..skip + length]);
            }
            done += length;
        }
        Ok(())
    }
}

fn read_exact(drive: &dyn DeviceRead, offset: u64, buffer: &mut [u8]) -> Result<(), String> {
    drive
        .read_exact_at(offset, buffer)
        .map_err(|error| format!("the drive could not be read at byte {offset}: {error}"))
}
