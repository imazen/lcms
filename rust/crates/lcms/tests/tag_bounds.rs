//! Regression tests for bounded tag-reader allocations on malformed inputs.

fn minimal_icc_with_tag(
    sig: [u8; 4],
    tag_payload: &[u8],
    declared_tag_size: Option<u32>,
) -> Vec<u8> {
    let tag_offset = 128 + 4 + 12;
    let total_size = tag_offset + tag_payload.len();
    let mut buf = vec![0u8; total_size];
    buf[0..4].copy_from_slice(&(total_size as u32).to_be_bytes());
    buf[12..16].copy_from_slice(b"mntr");
    buf[16..20].copy_from_slice(b"RGB ");
    buf[20..24].copy_from_slice(b"XYZ ");
    buf[36..40].copy_from_slice(b"acsp");
    // 1 tag
    buf[128..132].copy_from_slice(&1u32.to_be_bytes());
    buf[132..136].copy_from_slice(&sig);
    buf[136..140].copy_from_slice(&(tag_offset as u32).to_be_bytes());
    let tag_size = declared_tag_size.unwrap_or(tag_payload.len() as u32);
    buf[140..144].copy_from_slice(&tag_size.to_be_bytes());
    buf[tag_offset..].copy_from_slice(tag_payload);
    buf
}

#[test]
fn mlu_huge_count_does_not_oom() {
    // Minimized from fuzz crash-8b9ac894b72ffa957296b433daf77c37ea8ecf5e:
    // mluc tag with count = 0xdb00_0001, rec_len = 12 (~41.06 GiB entry table).
    let mut payload = Vec::new();
    payload.extend_from_slice(b"mluc\0\0\0\0");
    payload.extend_from_slice(&0xdb00_0001u32.to_be_bytes());
    payload.extend_from_slice(&12u32.to_be_bytes());
    payload.extend_from_slice(&[0u8; 22]);
    let icc = minimal_icc_with_tag(*b"desc", &payload, None);
    let prof = lcms::api::Profile::open(&icc).expect("profile header/dir are valid");
    assert!(prof.info(lcms::api::InfoType::Description).is_none());
}

#[test]
fn dict_huge_count_does_not_oom() {
    let mut payload = Vec::new();
    payload.extend_from_slice(b"dict\0\0\0\0");
    payload.extend_from_slice(&0xffff_ffffu32.to_be_bytes());
    payload.extend_from_slice(&16u32.to_be_bytes());
    let icc = minimal_icc_with_tag(*b"meta", &payload, None);
    let _prof = lcms::api::Profile::open(&icc).expect("profile header/dir are valid");
}

#[test]
fn mpe_sampled_curve_huge_count_does_not_oom() {
    // mpet with 1 curve-set element containing 1 segmented curve with samf count = u32::MAX.
    let mut payload = Vec::new();
    payload.extend_from_slice(b"mpet\0\0\0\0");
    payload.extend_from_slice(&1u16.to_be_bytes()); // in_ch
    payload.extend_from_slice(&1u16.to_be_bytes()); // out_ch
    payload.extend_from_slice(&1u32.to_be_bytes()); // n_elems
    // Position table: offset relative to mpet base (0) -> 24, size -> 44
    payload.extend_from_slice(&24u32.to_be_bytes());
    payload.extend_from_slice(&44u32.to_be_bytes());
    // cvst element at +24
    payload.extend_from_slice(b"cvst\0\0\0\0");
    payload.extend_from_slice(&1u16.to_be_bytes()); // in_ch
    payload.extend_from_slice(&1u16.to_be_bytes()); // out_ch
    // curve 0 position: offset relative to cvst base -> 20, size -> 24
    payload.extend_from_slice(&20u32.to_be_bytes());
    payload.extend_from_slice(&24u32.to_be_bytes());
    // Segmented curve at +20
    payload.extend_from_slice(b"curf\0\0\0\0");
    payload.extend_from_slice(&1u16.to_be_bytes()); // n_segments
    payload.extend_from_slice(&0u16.to_be_bytes()); // reserved
    payload.extend_from_slice(b"samf\0\0\0\0");
    payload.extend_from_slice(&u32::MAX.to_be_bytes());
    let icc = minimal_icc_with_tag(*b"A2B0", &payload, None);
    let _prof = lcms::api::Profile::open(&icc).expect("profile header/dir are valid");
}

#[test]
fn oversized_tag_directory_does_not_oom() {
    for (sig, ty) in [
        (*b"desc", *b"text"),
        (*b"cprt", *b"data"),
        (*b"chad", *b"sf32"),
        (*b"wtpt", *b"ui32"),
    ] {
        let mut payload = Vec::new();
        payload.extend_from_slice(&ty);
        payload.extend_from_slice(&[0u8; 16]);
        let icc = minimal_icc_with_tag(sig, &payload, Some(0x7fff_ffff));
        let _prof = lcms::api::Profile::open(&icc).expect("profile header/dir are valid");
    }
}

#[test]
fn lut8_huge_clut_does_not_oom() {
    let mut payload = Vec::new();
    payload.extend_from_slice(b"mft1\0\0\0\0");
    payload.push(4); // inch
    payload.push(4); // outch
    payload.push(255); // clutpts -> 255^4 * 4 > 4 GiB or huge
    payload.push(0); // pad
    payload.extend_from_slice(&[0u8; 36]); // 3x3 matrix
    payload.extend_from_slice(&[0u8; 4 * 256]); // input tables
    let icc = minimal_icc_with_tag(*b"A2B0", &payload, None);
    let _prof = lcms::api::Profile::open(&icc).expect("profile header/dir are valid");
}

#[test]
fn mab_huge_clut_does_not_oom() {
    // Minimized from fuzz oom-419a2167bbee3b76a750f7cf0a5860c112089be2:
    // mAB tag with 4x4 channels and grid [112, 112, 112, 112] -> 1.25 GiB CLUT.
    let mut payload = Vec::new();
    payload.extend_from_slice(b"mAB \0\0\0\0");
    payload.push(4); // inch
    payload.push(4); // outch
    payload.extend_from_slice(&[0u8; 2]); // pad
    payload.extend_from_slice(&0u32.to_be_bytes()); // off_b
    payload.extend_from_slice(&0u32.to_be_bytes()); // off_mat
    payload.extend_from_slice(&0u32.to_be_bytes()); // off_m
    payload.extend_from_slice(&32u32.to_be_bytes()); // off_clut = 32
    payload.extend_from_slice(&0u32.to_be_bytes()); // off_a
    payload.extend_from_slice(&[112u8; 16]); // grid
    payload.push(2); // precision 2 (u16)
    payload.extend_from_slice(&[0u8; 3]); // pad
    let icc = minimal_icc_with_tag(*b"A2B0", &payload, None);
    let _prof = lcms::api::Profile::open(&icc).expect("profile header/dir are valid");
}
