use skyward_bootimg::VendorBoot;

const PAGE: usize = 4096;
const TABLE: usize = 3 * PAGE;
const ENTRY: usize = 108;

fn put(bytes: &mut [u8], at: usize, value: u32) {
    bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

fn get(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}

fn stock() -> Vec<u8> {
    let mut image = vec![0; 5 * PAGE];
    image[..8].copy_from_slice(b"VNDRBOOT");
    for (at, val) in [
        (8, 4),
        (12, 4096),
        (24, 10),
        (2096, 2128),
        (2100, 3),
        (2112, 324),
        (2116, 3),
        (2120, 108),
        (2124, 4),
    ] {
        put(&mut image, at, val);
    }
    image[28..34].copy_from_slice(b"cmd=ok");
    image[PAGE..PAGE + 10].copy_from_slice(b"aaaRRRbbbb");
    image[2 * PAGE..2 * PAGE + 3].copy_from_slice(b"dtb");
    for (i, (size, offset, kind, name)) in [(4, 6, 0, b"last".as_slice()), (3, 0, 1, b"base"), (3, 3, 2, b"recovery")]
        .into_iter()
        .enumerate()
    {
        let at = TABLE + i * ENTRY;
        put(&mut image, at, size);
        put(&mut image, at + 4, offset);
        put(&mut image, at + 8, kind);
        image[at + 12..at + 12 + name.len()].copy_from_slice(name);
        put(&mut image, at + 44, i as u32 + 100);
    }
    image[4 * PAGE..4 * PAGE + 4].copy_from_slice(b"cfg\n");
    image
}

#[test]
fn replacing_recovery_moves_only_affected_sections_and_offsets() {
    let original = stock();
    let source = VendorBoot::parse(&original).unwrap();
    assert_eq!(source.recovery(), b"RRR");
    assert_eq!(source.replace_recovery(b"RRR").unwrap(), original);

    let new_ramdisk = vec![b'X'; PAGE];
    let packed = source.replace_recovery(&new_ramdisk).unwrap();
    assert_eq!(VendorBoot::parse(&packed).unwrap().recovery(), new_ramdisk);
    let mut header = original[..PAGE].to_vec();
    put(&mut header, 24, 4103);
    assert_eq!(&packed[..PAGE], header);
    assert_eq!(&packed[PAGE..PAGE + 3], b"aaa");
    assert_eq!(&packed[2 * PAGE + 3..2 * PAGE + 7], b"bbbb");
    assert_eq!(&packed[3 * PAGE..4 * PAGE], &original[2 * PAGE..TABLE]);
    let mut table = original[TABLE..4 * PAGE].to_vec();
    put(&mut table, 4, 4099);
    put(&mut table, 2 * ENTRY, 4096);
    assert_eq!(&packed[4 * PAGE..5 * PAGE], table);
    assert_eq!(&packed[5 * PAGE..], &original[4 * PAGE..]);
    assert_eq!(get(&packed, 24), 4103);
}

#[test]
fn recovery_can_follow_a_header_spanning_two_pages() {
    let full = stock();
    let mut image = full[..4096].to_vec();
    put(&mut image, 12, 2048);
    for section in full[4096..].as_chunks::<4096>().0 {
        image.extend_from_slice(&section[..2048]);
    }
    let source = VendorBoot::parse(&image).unwrap();
    assert_eq!(source.recovery(), b"RRR");
    assert_eq!(source.replace_recovery(b"RRR").unwrap(), image);
    let replaced = source.replace_recovery(b"new recovery").unwrap();
    assert_eq!(VendorBoot::parse(&replaced).unwrap().recovery(), b"new recovery");
    assert_eq!(&replaced[10240..10244], b"cfg\n");
}

#[test]
fn refuses_truncation_and_invalid_fragment_ranges() {
    assert!(VendorBoot::parse(&stock()[..4 * PAGE + 2]).is_err());
    for (at, value) in [(8, 3), (12, 0), (2096, 2000), (2112, 325), (2120, 107), (TABLE + 4, 4), (TABLE + 4, u32::MAX)] {
        let mut malformed = stock();
        put(&mut malformed, at, value);
        assert!(VendorBoot::parse(&malformed).is_err(), "field at offset {at}");
    }
}

#[test]
fn requires_exactly_one_recovery_fragment() {
    for (at, val) in [(TABLE + 2 * ENTRY + 8, 3), (TABLE + 8, 2)] {
        let mut malformed = stock();
        put(&mut malformed, at, val);
        assert!(VendorBoot::parse(&malformed).is_err());
    }
}
