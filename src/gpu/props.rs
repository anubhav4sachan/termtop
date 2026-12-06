//! GPU property stream (`GET_GPUPROPS`) and the static info derived from it.

/// Static facts shown without any counters running.
#[derive(Debug, Clone, PartialEq)]
pub struct GpuInfo {
    pub name: String,
    pub product_id: u32,
    pub shader_cores: u32,
    pub l2_kb: u32,
    pub ddk: String,
}

/// Most properties we will decode from one stream.
const MAX_PROPS: usize = 512;

// Property ids in the r32p1 stream (checked against the capture of the Mali-G57).
const PROP_PRODUCT_ID: u32 = 1;
const PROP_L2_LOG2_CACHE_SIZE: u32 = 14;
const PROP_RAW_SHADER_PRESENT: u32 = 25;

/// Decodes `(id, value)` pairs: each entry is a `u32` key (`id << 2 | size_code`) followed
/// by a `1 << size_code`-byte little-endian value. Stops at the first truncated entry.
pub fn parse_props(buf: &[u8]) -> Vec<(u32, u64)> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while out.len() < MAX_PROPS {
        let Some(k) = buf.get(i..i + 4) else { break };
        let key = u32::from_le_bytes([k[0], k[1], k[2], k[3]]);
        let width = 1usize << (key & 3);
        i += 4;
        let Some(v) = buf.get(i..i + width) else {
            break;
        };
        i += width;
        let value = v
            .iter()
            .rev()
            .fold(0u64, |acc, &b| (acc << 8) | u64::from(b));
        out.push((key >> 2, value));
    }
    out
}

fn product_name(id: u32) -> String {
    match id {
        0x9093 => "Mali-G57".to_string(),
        other => format!("Mali-0x{other:04x}"),
    }
}

pub fn gpu_info(props: &[(u32, u64)], ddk: &str) -> GpuInfo {
    let get = |id: u32| props.iter().find(|(i, _)| *i == id).map_or(0, |(_, v)| *v);
    let product_id = u32::try_from(get(PROP_PRODUCT_ID)).unwrap_or(0);
    let log2 = get(PROP_L2_LOG2_CACHE_SIZE);
    GpuInfo {
        name: product_name(product_id),
        product_id,
        shader_cores: get(PROP_RAW_SHADER_PRESENT).count_ones(),
        l2_kb: if (10..=41).contains(&log2) {
            u32::try_from(1u64 << (log2 - 10)).unwrap_or(0)
        } else {
            0
        },
        ddk: ddk.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &[u8] = include_bytes!("../../tests/fixtures/gpuprops.bin");

    fn get(p: &[(u32, u64)], id: u32) -> u64 {
        p.iter()
            .find(|(i, _)| *i == id)
            .unwrap_or_else(|| panic!("id {id}"))
            .1
    }

    #[test]
    fn parse_props_fixture() {
        assert_eq!(FIXTURE.len(), 723);
        let p = parse_props(FIXTURE);
        assert_eq!(get(&p, 1), 0x9093);
        assert_eq!(get(&p, 13), 6);
        assert_eq!(get(&p, 14), 19);
        assert_eq!(get(&p, 25), 0x10005);
        assert_eq!(get(&p, 12), 0x1_5c2c_5000, "8-byte values decode");
    }

    #[test]
    fn parse_props_truncated_is_safe() {
        for n in 0..=FIXTURE.len() {
            let p = parse_props(&FIXTURE[..n]);
            assert!(p.len() <= 128);
        }
        assert!(parse_props(&[]).is_empty());
        assert!(parse_props(&[0xff, 0xff, 0xff]).is_empty());
        // key announces an 8-byte value but only 2 bytes follow
        assert!(parse_props(&[0x07, 0x00, 0x00, 0x00, 1, 2]).is_empty());
    }

    #[test]
    fn gpu_info_from_fixture() {
        let i = gpu_info(&parse_props(FIXTURE), "K:r32p1-00bet4(GPL)");
        assert_eq!(i.name, "Mali-G57");
        assert_eq!(i.product_id, 0x9093);
        assert_eq!(i.shader_cores, 3, "mask 0x10005 has three bits");
        assert_eq!(i.l2_kb, 512);
        assert_eq!(i.ddk, "K:r32p1-00bet4(GPL)");
    }

    #[test]
    fn unknown_product_and_missing_props_are_safe() {
        let i = gpu_info(&[(1, 0x1234), (14, 99)], "x");
        assert_eq!(i.name, "Mali-0x1234");
        assert_eq!(
            (i.shader_cores, i.l2_kb),
            (0, 0),
            "missing or absurd values are 0, not a panic"
        );
        assert_eq!(gpu_info(&[], "x").name, "Mali-0x0000");
    }
}
