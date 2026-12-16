use anyhow::{Context, Result, bail, ensure};
use std::ops::Range;

// Android's vendor_boot_img_hdr_v4 and vendor_ramdisk_table_entry_v4.
const HEADER_SIZE: usize = 2128;
const PAGE_SIZE: usize = 12;
const RAMDISK_SIZE: usize = 24;
const HEADER_SIZE_FIELD: usize = 2096;
const DTB_SIZE: usize = 2100;
const TABLE_SIZE: usize = 2112;
const ENTRY_COUNT: usize = 2116;
const ENTRY_SIZE: usize = 2120;
const BOOTCONFIG_SIZE: usize = 2124;
const V4_ENTRY_SIZE: usize = 108;
const RECOVERY: usize = 2;

/// A vendor boot v4 image with one recovery ramdisk fragment.
pub struct VendorBoot<'a> {
    bytes: &'a [u8],
    page: usize,
    ramdisk: Range<usize>,
    dtb: Range<usize>,
    table: Range<usize>,
    table_end: usize,
    end: usize,
    entry_size: usize,
    recovery_entry: usize,
    recovery: Range<usize>,
}

impl<'a> VendorBoot<'a> {
    pub fn parse(bytes: &'a [u8]) -> Result<Self> {
        ensure!(bytes.len() >= HEADER_SIZE && bytes.starts_with(b"VNDRBOOT"), "not a vendor boot image");
        ensure!(word(bytes, 8) == 4, "expected vendor boot header v4");
        let page = word(bytes, PAGE_SIZE);
        let header = word(bytes, HEADER_SIZE_FIELD);
        ensure!(
            header == HEADER_SIZE && page.is_power_of_two(),
            "invalid vendor boot header size or page size"
        );

        let ramdisk = section(aligned(header, page)?, word(bytes, RAMDISK_SIZE), bytes.len())?;
        let dtb = section(aligned(ramdisk.end, page)?, word(bytes, DTB_SIZE), bytes.len())?;
        let table = section(aligned(dtb.end, page)?, word(bytes, TABLE_SIZE), bytes.len())?;
        let table_end = aligned(table.end, page)?;
        let bootconfig = section(table_end, word(bytes, BOOTCONFIG_SIZE), bytes.len())?;
        let end = aligned(bootconfig.end, page)?;
        ensure!(end <= bytes.len(), "vendor boot image is missing its final page");

        let entry_size = word(bytes, ENTRY_SIZE);
        let entries = word(bytes, ENTRY_COUNT);
        ensure!(
            entry_size >= V4_ENTRY_SIZE && entries.checked_mul(entry_size) == Some(table.len()),
            "invalid vendor ramdisk table size"
        );
        let (recovery_entry, recovery) = recovery_in(&bytes[table.clone()], entry_size, ramdisk.len())?;
        Ok(Self {
            bytes,
            page,
            ramdisk,
            dtb,
            table,
            table_end,
            end,
            entry_size,
            recovery_entry,
            recovery,
        })
    }

    /// The encoded length, without partition padding or an AVB footer.
    pub fn image_size(&self) -> usize {
        self.end
    }

    pub fn recovery(&self) -> &'a [u8] {
        &self.bytes[self.ramdisk.start + self.recovery.start..self.ramdisk.start + self.recovery.end]
    }

    /// Replace the recovery fragment, retaining every other fragment, DTB,
    /// bootconfig, and all table fields other than the sizes and offsets.
    pub fn replace_recovery(&self, fragment: &[u8]) -> Result<Vec<u8>> {
        ensure!(!fragment.is_empty(), "the replacement recovery ramdisk is empty");
        if fragment == self.recovery() {
            return Ok(self.bytes[..self.end].to_vec());
        }
        let ramdisk_size = self.ramdisk.len() - self.recovery.len() + fragment.len();
        let mut out = self.bytes[..self.ramdisk.start].to_vec();
        put_word(&mut out, RAMDISK_SIZE, ramdisk_size)?;
        out.extend_from_slice(&self.bytes[self.ramdisk.start..self.ramdisk.start + self.recovery.start]);
        out.extend_from_slice(fragment);
        out.extend_from_slice(&self.bytes[self.ramdisk.start + self.recovery.end..self.ramdisk.end]);
        out.resize(aligned(out.len(), self.page)?, 0);
        out.extend_from_slice(&self.bytes[self.dtb.start..self.table.start]);
        let table_start = out.len();
        out.extend_from_slice(&self.bytes[self.table.start..self.table_end]);
        self.update_table(&mut out[table_start..table_start + self.table.len()], fragment.len())?;
        out.extend_from_slice(&self.bytes[self.table_end..self.end]);
        Ok(out)
    }

    fn update_table(&self, table: &mut [u8], new_size: usize) -> Result<()> {
        for (index, entry) in table.chunks_exact_mut(self.entry_size).enumerate() {
            if index == self.recovery_entry {
                put_word(entry, 0, new_size)?;
            } else {
                let offset = word(entry, 4);
                if offset >= self.recovery.end {
                    put_word(entry, 4, offset - self.recovery.len() + new_size)?;
                }
            }
        }
        Ok(())
    }
}

fn recovery_in(table: &[u8], entry_size: usize, ramdisk_size: usize) -> Result<(usize, Range<usize>)> {
    let mut ranges = Vec::new();
    let mut recovery = None;
    for (index, entry) in table.chunks_exact(entry_size).enumerate() {
        let range = section(word(entry, 4), word(entry, 0), ramdisk_size)?;
        ensure!(!range.is_empty(), "empty vendor ramdisk fragment");
        if word(entry, 8) == RECOVERY && recovery.replace((index, range.clone())).is_some() {
            bail!("more than one recovery fragment in vendor boot");
        }
        ranges.push(range);
    }
    ranges.sort_unstable_by_key(|range| range.start);
    ensure!(
        ranges.windows(2).all(|pair| pair[0].end <= pair[1].start),
        "overlapping vendor ramdisk fragments"
    );
    recovery.context("no recovery fragment in vendor boot")
}

fn section(start: usize, size: usize, limit: usize) -> Result<Range<usize>> {
    let end = start
        .checked_add(size)
        .filter(|end| *end <= limit)
        .context("vendor boot section runs past its end")?;
    Ok(start..end)
}

fn aligned(value: usize, page: usize) -> Result<usize> {
    Ok(value.checked_add(page - 1).context("vendor boot section alignment overflows")? & !(page - 1))
}

fn word(bytes: &[u8], at: usize) -> usize {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize
}

fn put_word(bytes: &mut [u8], at: usize, value: usize) -> Result<()> {
    bytes[at..at + 4].copy_from_slice(&u32::try_from(value).context("vendor boot field exceeds 32 bits")?.to_le_bytes());
    Ok(())
}
