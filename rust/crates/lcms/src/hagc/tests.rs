//! Unit and regression tests for `lcms::hagc` (shared fixed byte vectors
//! matching `imazen/zentone`).

use super::*;

#[test]
fn shared_fixed_vectors_and_security_regressions() {
    let rwtmo_bytes: [u8; 5] = [0x00, 0x40, 0x59, 0xDC, 0x80];
    let meta = Metadata::from_st2094_50_bytes(&rwtmo_bytes).unwrap();
    assert_eq!(meta.to_st2094_50_bytes().unwrap(), rwtmo_bytes);
    let sdr = meta.compile(0.0);
    assert!((sdr.map_rgb([1.0, 1.0, 1.0])[0] - 0.5).abs() < 1e-3);

    let pchip_bytes: [u8; 17] = [
        0x00, 0x40, 0x4E, 0x20, 0x14, 0x00, 0x00, 0x00, 0x0C, 0x03, 0xE8, 0x0F, 0xA0, 0x00, 0x00,
        0x4E, 0x20,
    ];
    let p_meta = Metadata::from_st2094_50_bytes(&pchip_bytes).unwrap();
    assert_eq!(p_meta.to_st2094_50_bytes().unwrap(), pchip_bytes);
    let p_tm = p_meta.compile(0.0);
    let out = p_tm.map_rgb([2.5, 1.25, 0.5]);
    assert!((out[0] - 1.25).abs() < 1e-4);

    // M1: 1-point curve + NaN/Inf never panics.
    let one_pt = Metadata::new(
        2.0,
        Chromaticities::Bt2020,
        vec![Alternate {
            hdr_headroom: 0.0,
            mixing: ComponentMixing::max_rgb(),
            curve: GainCurve::new(vec![ControlPoint {
                x: 1.0,
                y: -1.0,
                m: 0.0,
            }])
            .unwrap(),
        }],
    )
    .unwrap();
    let tm1 = one_pt.compile_icc(0.0);
    for s in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let _ = tm1.map_rgb([s, 0.5, 0.5]);
        let _ = tm1.map_rgb([s, s, s]);
    }

    // M2: Steep wire slopes produce finite outputs for finite pixels.
    let mut steep = vec![0x00, 0x40];
    steep.extend_from_slice(&20_000u16.to_be_bytes());
    steep.push((1u8 << 4) | (2u8 << 2));
    steep.extend_from_slice(&0u16.to_be_bytes());
    steep.push(0x00);
    steep.push(1u8 << 3);
    steep.extend_from_slice(&0u16.to_be_bytes());
    steep.extend_from_slice(&64_000u16.to_be_bytes());
    steep.extend_from_slice(&0u16.to_be_bytes());
    steep.extend_from_slice(&0u16.to_be_bytes());
    steep.extend_from_slice(&35_999u16.to_be_bytes());
    steep.extend_from_slice(&35_999u16.to_be_bytes());
    let tm2 = Metadata::from_st2094_50_bytes(&steep)
        .unwrap()
        .compile_icc(0.0);
    let mapped = tm2.map_rgb([1.0, 0.0, 0.5]);
    assert!(mapped.iter().all(|v| v.is_finite()));
    assert_eq!(mapped[1], 0.0);

    // M4: Alternate count 5 clamped to 4; non-zero reserved mixing bits rejected.
    let mut five = vec![0x00, 0x40];
    five.extend_from_slice(&50_000u16.to_be_bytes());
    five.push((5u8 << 4) | (2u8 << 2));
    for i in 0..4u16 {
        five.extend_from_slice(&(i * 10_000).to_be_bytes());
        five.push(0x00);
        five.push(0x04);
        five.extend_from_slice(&1_000u16.to_be_bytes());
        five.extend_from_slice(&5_000u16.to_be_bytes());
    }
    assert_eq!(
        Metadata::from_st2094_50_bytes(&five)
            .unwrap()
            .alternates()
            .len(),
        4
    );
    let mut bad_mix = vec![0x00, 0x40];
    bad_mix.extend_from_slice(&20_000u16.to_be_bytes());
    bad_mix.push((1u8 << 4) | (2u8 << 2));
    bad_mix.extend_from_slice(&0u16.to_be_bytes());
    bad_mix.push(0x01);
    bad_mix.push(0x04);
    bad_mix.extend_from_slice(&1_000u16.to_be_bytes());
    bad_mix.extend_from_slice(&0u16.to_be_bytes());
    assert_eq!(
        *Metadata::from_st2094_50_bytes(&bad_mix)
            .unwrap_err()
            .error(),
        Error::NonZeroReservedBits
    );

    // M5: Wrong-sign Y fails serialization with typed error.
    let bad_sign = Metadata::new(
        2.0,
        Chromaticities::Bt2020,
        vec![Alternate {
            hdr_headroom: 0.0,
            mixing: ComponentMixing::max_rgb(),
            curve: GainCurve::from_pchip_points(&[(1.0, 1.0)]).unwrap(),
        }],
    )
    .unwrap();
    assert_eq!(
        *bad_sign.to_st2094_50_bytes().unwrap_err().error(),
        Error::UnrepresentableGainSign {
            alternate: 0,
            index: 0
        }
    );

    // M7: Zero-alternate SMPTE identity vs ICC clamp.
    let zero_alt = Metadata::new(2.0, Chromaticities::Bt2020, Vec::new()).unwrap();
    assert_eq!(
        zero_alt.compile(1.0).map_rgb([-0.5, 1.2, 5.0]),
        [-0.5, 1.2, 5.0]
    );
    assert_eq!(
        zero_alt.compile_icc(1.0).map_rgb([-0.5, 1.2, 5.0]),
        [0.0, 1.2, 2.0]
    );

    // S3: +inf target headroom clamps to 6.0, not SDR.
    assert_eq!(
        meta.compile(f32::INFINITY).map_rgb([3.0, 1.5, 0.5]),
        [3.0, 1.5, 0.5]
    );
}

#[test]
fn wire_compresses_common_mixing_and_curve_params() {
    let shared = Metadata::new(
        2.0,
        Chromaticities::Bt2020,
        vec![
            Alternate::new(
                0.0,
                ComponentMixing::max_rgb(),
                GainCurve::from_pchip_points(&[(0.0, 0.0), (1.0, -0.3), (4.0, -2.0)]).unwrap(),
            ),
            Alternate::new(
                1.0,
                ComponentMixing::max_rgb(),
                GainCurve::from_pchip_points(&[(0.0, 0.0), (1.0, -0.1), (4.0, -1.0)]).unwrap(),
            ),
            Alternate::new(
                3.5,
                ComponentMixing::max_rgb(),
                GainCurve::from_pchip_points(&[(0.0, 0.0), (1.0, 0.4), (4.0, 1.2)]).unwrap(),
            ),
        ],
    )
    .unwrap();
    let bytes = shared.to_st2094_50_bytes().unwrap();
    assert_eq!(bytes[4] & 0x03, 0x03);
    assert_eq!(bytes.len(), 37);
    let rt = Metadata::from_st2094_50_bytes(&bytes).unwrap();
    assert_eq!(rt.alternates().len(), 3);
    for target in [0.0, 0.5, 1.5, 2.75] {
        assert_eq!(
            shared.compile(target).map_rgb([3.0, 1.5, 0.5]),
            rt.compile(target).map_rgb([3.0, 1.5, 0.5])
        );
    }

    // Proportional custom weights normalize to max_c=50_000 and share common_mixing.
    let prop = Metadata::new(
        2.0,
        Chromaticities::DisplayP3,
        vec![
            Alternate::new(
                0.0,
                ComponentMixing::custom(0.2, 0.4, 0.0, 0.0, 0.0, 0.0).unwrap(),
                GainCurve::from_pchip_points(&[(0.0, 0.0), (4.0, -2.0)]).unwrap(),
            ),
            Alternate::new(
                1.0,
                ComponentMixing::custom(0.5, 1.0, 0.0, 0.0, 0.0, 0.0).unwrap(),
                GainCurve::from_pchip_points(&[(0.0, 0.0), (2.0, -0.5), (4.0, -1.0)]).unwrap(),
            ),
        ],
    )
    .unwrap();
    let pbytes = prop.to_st2094_50_bytes().unwrap();
    assert_eq!(pbytes[4] & 0x03, 0x02);
    let prt = Metadata::from_st2094_50_bytes(&pbytes).unwrap();
    assert_eq!(
        prt.alternates()[0].mixing.normalized_weights(),
        prt.alternates()[1].mixing.normalized_weights()
    );
}
