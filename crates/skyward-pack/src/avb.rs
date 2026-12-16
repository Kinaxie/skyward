//! The footer a recovery image ends in for the bootloader to verify it by:
//! an unsigned vbmeta image holding the image's digest, laid out over the
//! whole partition as avbtool's `add_hash_footer --algorithm NONE` lays it.
//! This local descriptor does not change any digest in the phone's separate,
//! signed vbmeta partition.

use anyhow::{ensure, Result};
use sha2::{Digest, Sha256};

/// The unit avbtool lays an image and its vbmeta image out in.
const BLOCK: usize = 4096;
const FOOTER_LEN: usize = 64;
const HEADER_LEN: usize = 256;
const TAG_HASH: u64 = 2;
const RELEASE: &[u8] = b"skyward-pack";

/// `image` grown to fill a `partition_size`-byte partition named
/// `partition`: the image, its vbmeta image from the next block on, and the
/// footer locating that in the partition's last bytes, zeros between. The
/// vbmeta image carries `rollback_index`, which the bootloader holds against
/// its stored one per partition: a stock recovery written there first set
/// the bar, and a lower image is refused as a rollback even unlocked.
pub fn footed(image: &[u8], partition: &str, partition_size: usize, salt: &[u8], rollback_index: u64) -> Result<Vec<u8>> {
    let digest = Sha256::new().chain_update(salt).chain_update(image).finalize();
    let vbmeta = vbmeta(&hash_descriptor(image.len() as u64, partition, salt, &digest), rollback_index);
    let offset = image.len().next_multiple_of(BLOCK);
    let end = offset + vbmeta.len().next_multiple_of(BLOCK);
    ensure!(
        end + BLOCK <= partition_size,
        "a {}-byte image and its vbmeta image do not fit a {partition_size}-byte {partition} partition beside its footer",
        image.len()
    );
    let mut out = Vec::with_capacity(partition_size);
    out.extend_from_slice(image);
    out.resize(offset, 0);
    out.extend_from_slice(&vbmeta);
    out.resize(partition_size - FOOTER_LEN, 0);
    out.extend_from_slice(b"AVBf");
    out.extend_from_slice(&1u32.to_be_bytes());
    out.extend_from_slice(&0u32.to_be_bytes());
    for n in [image.len(), offset, vbmeta.len()] {
        out.extend_from_slice(&(n as u64).to_be_bytes());
    }
    out.resize(partition_size, 0);
    Ok(out)
}

/// A descriptor saying the first `image_size` bytes of `partition`, salted
/// with `salt`, hash to `digest` under SHA-256.
fn hash_descriptor(image_size: u64, partition: &str, salt: &[u8], digest: &[u8]) -> Vec<u8> {
    let mut algorithm = [0u8; 32];
    algorithm[..6].copy_from_slice(b"sha256");
    let mut d = Vec::new();
    d.extend_from_slice(&TAG_HASH.to_be_bytes());
    // How many bytes follow these first sixteen, once they are known.
    d.extend_from_slice(&0u64.to_be_bytes());
    d.extend_from_slice(&image_size.to_be_bytes());
    d.extend_from_slice(&algorithm);
    // The lengths of the name, salt and digest, then the flags.
    for n in [partition.len(), salt.len(), digest.len(), 0] {
        d.extend_from_slice(&(n as u32).to_be_bytes());
    }
    d.extend_from_slice(&[0; 60]);
    d.extend_from_slice(partition.as_bytes());
    d.extend_from_slice(salt);
    d.extend_from_slice(digest);
    d.resize(d.len().next_multiple_of(8), 0);
    let following = (d.len() - 16) as u64;
    d[8..16].copy_from_slice(&following.to_be_bytes());
    d
}

/// An unsigned vbmeta image holding `descriptors`: its header, an empty
/// authentication block and the descriptors as its auxiliary block.
fn vbmeta(descriptors: &[u8], rollback_index: u64) -> Vec<u8> {
    let aux = descriptors.len().next_multiple_of(64);
    let mut v = Vec::with_capacity(HEADER_LEN + aux);
    v.extend_from_slice(b"AVB0");
    // The libavb version it needs, 1.0.
    v.extend_from_slice(&1u32.to_be_bytes());
    v.extend_from_slice(&0u32.to_be_bytes());
    v.extend_from_slice(&0u64.to_be_bytes());
    v.extend_from_slice(&(aux as u64).to_be_bytes());
    // No signing algorithm.
    v.extend_from_slice(&0u32.to_be_bytes());
    // The offsets and sizes of the hash, the signature, the public key, its
    // metadata and the descriptors, then the rollback index, which ends the
    // eleven 8-byte fields of the header at the flags.
    let n = descriptors.len();
    let fields: [u64; 11] = [0, 0, 0, 0, n as u64, 0, n as u64, 0, 0, n as u64, rollback_index];
    for field in fields {
        v.extend_from_slice(&field.to_be_bytes());
    }
    // The flags, and the four zero bytes before the release string.
    v.extend_from_slice(&0u32.to_be_bytes());
    v.extend_from_slice(&0u32.to_be_bytes());
    v.extend_from_slice(RELEASE);
    v.resize(HEADER_LEN, 0);
    v.extend_from_slice(descriptors);
    v.resize(HEADER_LEN + aux, 0);
    v
}

#[derive(Debug, PartialEq, Eq)]
pub struct StockMetadata {
    pub original_image_size: usize,
    pub rollback_index: u64,
}

pub fn stock_metadata(stock: &[u8]) -> Option<StockMetadata> {
    let footer_offset = stock.len().checked_sub(FOOTER_LEN)?;
    let footer = &stock[footer_offset..];
    if !footer.starts_with(b"AVBf") {
        return None;
    }
    let original_image_size = usize::try_from(be_u64(footer, 12)?).ok()?;
    let vbmeta_offset = usize::try_from(be_u64(footer, 20)?).ok()?;
    let vbmeta_size = usize::try_from(be_u64(footer, 28)?).ok()?;
    if original_image_size > vbmeta_offset {
        return None;
    }
    let vbmeta = stock[..footer_offset].get(vbmeta_offset..vbmeta_offset.checked_add(vbmeta_size)?)?;
    let header = vbmeta.get(..HEADER_LEN)?;
    if !header.starts_with(b"AVB0") {
        return None;
    }
    let auth_size = usize::try_from(be_u64(header, 12)?).ok()?;
    let aux_size = usize::try_from(be_u64(header, 20)?).ok()?;
    if HEADER_LEN.checked_add(auth_size)?.checked_add(aux_size)? > vbmeta_size {
        return None;
    }
    let rollback_index = be_u64(header, 112)?;
    Some(StockMetadata { original_image_size, rollback_index })
}

fn be_u64(bytes: &[u8], offset: usize) -> Option<u64> {
    Some(u64::from_be_bytes(bytes.get(offset..offset + 8)?.try_into().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SALT: [u8; 32] = [0x5a; 32];

    /// What avbtool 1.4.0 makes of `len` bytes of `S`, given by
    /// `add_hash_footer --partition_size 81920 --partition_name recovery
    /// --algorithm NONE --salt 5a…5a --internal_release_string skyward-pack`.
    fn avbtool(len: usize) -> &'static [u8] {
        match len {
            4096 => include_bytes!("../tests/avb-footer-4096.bin"),
            1000 => include_bytes!("../tests/avb-footer-1000.bin"),
            _ => unreachable!(),
        }
    }

    #[test]
    fn the_footer_is_avbtools_byte_for_byte() {
        for len in [4096, 1000] {
            let got = footed(&vec![b'S'; len], "recovery", 81920, &SALT, 0).unwrap();
            assert!(got == avbtool(len), "a {len}-byte image");
        }
    }

    #[test]
    fn an_image_that_leaves_no_room_for_its_vbmeta_and_footer_is_refused() {
        let image = vec![b'S'; 8192];
        assert!(footed(&image, "recovery", 16384, &SALT, 0).is_ok(), "a block each for the vbmeta image and the footer");
        assert!(footed(&image, "recovery", 12288, &SALT, 0).is_err());
    }

    #[test]
    fn malformed_footer_ranges_are_refused() {
        let stock = avbtool(4096);
        let footer = stock.len() - FOOTER_LEN;
        for (field, value) in [(12, 4097u64), (20, u64::MAX), (28, 255), (28, 256), (28, stock.len() as u64)] {
            let mut invalid = stock.to_vec();
            invalid[footer + field..footer + field + 8].copy_from_slice(&value.to_be_bytes());
            assert_eq!(stock_metadata(&invalid), None, "footer field {field} = {value}");
        }
    }

    #[test]
    fn a_vbmeta_extent_can_include_trailing_padding() {
        let mut stock = avbtool(4096).to_vec();
        let field = stock.len() - FOOTER_LEN + 28;
        stock[field..field + 8].copy_from_slice(&4096u64.to_be_bytes());
        assert_eq!(stock_metadata(&stock), Some(StockMetadata { original_image_size: 4096, rollback_index: 0 }));
    }

    #[test]
    fn the_rollback_index_is_carried_from_the_stock_image() {
        for len in [4096, 1000] {
            let stock = avbtool(len);
            assert_eq!(stock_metadata(stock), Some(StockMetadata { original_image_size: len, rollback_index: 0 }));
        }
        let mut raised = avbtool(4096).to_vec();
        let footer = raised.len() - FOOTER_LEN;
        let offset = u64::from_be_bytes(raised[footer + 20..footer + 28].try_into().unwrap()) as usize;
        raised[offset + 112..offset + 120].copy_from_slice(&1u64.to_be_bytes());
        assert_eq!(stock_metadata(&raised).unwrap().rollback_index, 1, "a stock image set at 1");
        assert_eq!(stock_metadata(&[0; 512]), None, "not an image with a footer");
    }
}
