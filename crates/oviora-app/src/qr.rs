//! Minimal pure-Rust ISO/IEC 18004 QR code encoder (Byte mode, ECC Medium, versions 1..=10)
//! for rendering the invite link QR in `ui/home-dialogs.slint` without adding an external crate.

use slint::{Image, Rgb8Pixel, SharedPixelBuffer};

/// Version parameters for ECC Level M (versions 1..=10):
/// `(total_codewords, ec_per_block, group1_blocks, group1_data, group2_blocks, group2_data, align_centers)`.
struct VersionSpec {
    total: usize,
    ec_per_block: usize,
    g1_blocks: usize,
    g1_data: usize,
    g2_blocks: usize,
    g2_data: usize,
    align: &'static [usize],
}

const VERSIONS: [VersionSpec; 10] = [
    VersionSpec { total: 26, ec_per_block: 10, g1_blocks: 1, g1_data: 16, g2_blocks: 0, g2_data: 0, align: &[] },
    VersionSpec { total: 44, ec_per_block: 16, g1_blocks: 1, g1_data: 28, g2_blocks: 0, g2_data: 0, align: &[6, 18] },
    VersionSpec { total: 70, ec_per_block: 26, g1_blocks: 1, g1_data: 44, g2_blocks: 0, g2_data: 0, align: &[6, 22] },
    VersionSpec { total: 100, ec_per_block: 18, g1_blocks: 2, g1_data: 32, g2_blocks: 0, g2_data: 0, align: &[6, 26] },
    VersionSpec { total: 134, ec_per_block: 24, g1_blocks: 2, g1_data: 43, g2_blocks: 0, g2_data: 0, align: &[6, 30] },
    VersionSpec { total: 172, ec_per_block: 16, g1_blocks: 4, g1_data: 27, g2_blocks: 0, g2_data: 0, align: &[6, 34] },
    VersionSpec { total: 196, ec_per_block: 18, g1_blocks: 4, g1_data: 31, g2_blocks: 0, g2_data: 0, align: &[6, 22, 38] },
    VersionSpec { total: 242, ec_per_block: 22, g1_blocks: 2, g1_data: 38, g2_blocks: 2, g2_data: 39, align: &[6, 24, 42] },
    VersionSpec { total: 292, ec_per_block: 22, g1_blocks: 3, g1_data: 36, g2_blocks: 2, g2_data: 37, align: &[6, 26, 46] },
    VersionSpec { total: 346, ec_per_block: 26, g1_blocks: 4, g1_data: 43, g2_blocks: 1, g2_data: 44, align: &[6, 28, 50] },
];

/// Encoded QR matrix (`size x size` booleans, `true` = dark module).
pub struct QrMatrix {
    pub size: usize,
    pub modules: Vec<bool>,
}

impl QrMatrix {
    pub fn get(&self, x: usize, y: usize) -> bool {
        self.modules[y * self.size + x]
    }
}

/// Encodes `text` as a QR code (Byte mode, ECC Medium). Returns `None` if empty or too long (>211 bytes).
pub fn encode(text: &str) -> Option<QrMatrix> {
    let data = text.as_bytes();
    if data.is_empty() {
        return None;
    }
    // Choose smallest version whose data capacity fits: 4-bit mode + 8/16-bit length + payload
    let (ver, spec) = VERSIONS.iter().enumerate().find_map(|(i, s)| {
        let v = i + 1;
        let cap_bytes = s.g1_blocks * s.g1_data + s.g2_blocks * s.g2_data;
        let len_bits = if v <= 9 { 8 } else { 16 };
        let needed_bits = 4 + len_bits + data.len() * 8;
        (needed_bits <= cap_bytes * 8).then_some((v, s))
    })?;

    let cap_bytes = spec.g1_blocks * spec.g1_data + spec.g2_blocks * spec.g2_data;
    let mut bits = BitBuf::default();
    bits.push(0b0100, 4); // Byte mode
    bits.push(data.len() as u32, if ver <= 9 { 8 } else { 16 });
    for &b in data {
        bits.push(u32::from(b), 8);
    }
    let terminator = (cap_bytes * 8 - bits.len()).min(4);
    bits.push(0, terminator);
    while !bits.len().is_multiple_of(8) {
        bits.push(0, 1);
    }
    let mut pad_idx = 0;
    while bits.bytes.len() < cap_bytes {
        bits.bytes.push(if pad_idx % 2 == 0 { 0xEC } else { 0x11 });
        pad_idx += 1;
    }

    // Split into blocks and compute Reed-Solomon EC codewords
    let poly = rs_generator(spec.ec_per_block);
    let mut data_blocks: Vec<&[u8]> = Vec::new();
    let mut ec_blocks: Vec<Vec<u8>> = Vec::new();
    let mut off = 0;
    for _ in 0..spec.g1_blocks {
        let blk = &bits.bytes[off..off + spec.g1_data];
        data_blocks.push(blk);
        ec_blocks.push(rs_remainder(blk, &poly));
        off += spec.g1_data;
    }
    for _ in 0..spec.g2_blocks {
        let blk = &bits.bytes[off..off + spec.g2_data];
        data_blocks.push(blk);
        ec_blocks.push(rs_remainder(blk, &poly));
        off += spec.g2_data;
    }

    // Interleave data codewords, then EC codewords
    let mut codewords = Vec::with_capacity(spec.total);
    let max_data = spec.g1_data.max(spec.g2_data);
    for i in 0..max_data {
        for blk in &data_blocks {
            if let Some(&b) = blk.get(i) {
                codewords.push(b);
            }
        }
    }
    for i in 0..spec.ec_per_block {
        for blk in &ec_blocks {
            codewords.push(blk[i]);
        }
    }

    // Place function patterns
    let size = ver * 4 + 17;
    let mut grid = vec![false; size * size];
    let mut func = vec![false; size * size];
    draw_function_patterns(ver, spec.align, size, &mut grid, &mut func);
    draw_codewords(size, &codewords, &mut grid, &func);

    // Pick mask 0..8 with lowest penalty
    let mut best_mask = 0u8;
    let mut best_penalty = u32::MAX;
    let mut best_grid = grid.clone();
    for mask in 0..8u8 {
        let mut candidate = grid.clone();
        apply_mask(size, mask, &mut candidate, &func);
        draw_format_bits(size, mask, &mut candidate);
        let p = penalty_score(size, &candidate);
        if p < best_penalty {
            best_penalty = p;
            best_mask = mask;
            best_grid = candidate;
        }
    }
    let _ = best_mask;
    Some(QrMatrix { size, modules: best_grid })
}

/// Renders `text` into a crisp Slint `Image` (dark `#0e0d12` modules on `#ffffff`, quiet zone = 4).
pub fn render_image(text: &str) -> Image {
    let Some(qr) = encode(text) else {
        return Image::default();
    };
    let border = 4usize;
    let total_mods = qr.size + border * 2;
    let scale = (320 / total_mods).clamp(4, 10);
    let px_size = total_mods * scale;
    let mut buf = SharedPixelBuffer::<Rgb8Pixel>::new(px_size as u32, px_size as u32);
    let white = Rgb8Pixel { r: 255, g: 255, b: 255 };
    let dark = Rgb8Pixel { r: 14, g: 13, b: 18 };
    let slice = buf.make_mut_slice();
    slice.fill(white);
    for my in 0..qr.size {
        for mx in 0..qr.size {
            if !qr.get(mx, my) {
                continue;
            }
            let x0 = (mx + border) * scale;
            let y0 = (my + border) * scale;
            for dy in 0..scale {
                let row = (y0 + dy) * px_size + x0;
                slice[row..row + scale].fill(dark);
            }
        }
    }
    Image::from_rgb8(buf)
}

#[derive(Default)]
struct BitBuf {
    bytes: Vec<u8>,
    bit_len: usize,
}

impl BitBuf {
    fn len(&self) -> usize {
        self.bit_len
    }

    fn push(&mut self, val: u32, count: usize) {
        for i in (0..count).rev() {
            let bit = ((val >> i) & 1) as u8;
            if self.bit_len.is_multiple_of(8) {
                self.bytes.push(0);
            }
            if bit != 0 {
                let last = self.bytes.last_mut().unwrap();
                *last |= 1 << (7 - (self.bit_len % 8));
            }
            self.bit_len += 1;
        }
    }
}

fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut z = 0u8;
    for _ in 0..8 {
        if b & 1 != 0 {
            z ^= a;
        }
        let hi = a & 0x80;
        a <<= 1;
        if hi != 0 {
            a ^= 0x1D;
        }
        b >>= 1;
    }
    z
}

fn rs_generator(degree: usize) -> Vec<u8> {
    let mut poly = vec![0u8; degree];
    poly[degree - 1] = 1;
    let mut root = 1u8;
    for _ in 0..degree {
        for j in 0..degree {
            poly[j] = gf_mul(poly[j], root);
            if j + 1 < degree {
                poly[j] ^= poly[j + 1];
            }
        }
        root = gf_mul(root, 2);
    }
    poly
}

fn rs_remainder(data: &[u8], poly: &[u8]) -> Vec<u8> {
    let mut rem = vec![0u8; poly.len()];
    for &b in data {
        let factor = b ^ rem[0];
        rem.rotate_left(1);
        *rem.last_mut().unwrap() = 0;
        for (r, &g) in rem.iter_mut().zip(poly) {
            *r ^= gf_mul(g, factor);
        }
    }
    rem
}

fn set_func(size: usize, x: usize, y: usize, dark: bool, grid: &mut [bool], func: &mut [bool]) {
    grid[y * size + x] = dark;
    func[y * size + x] = true;
}

fn draw_finder(size: usize, cx: usize, cy: usize, grid: &mut [bool], func: &mut [bool]) {
    for dy in -4isize..=4 {
        for dx in -4isize..=4 {
            let x = cx as isize + dx;
            let y = cy as isize + dy;
            if x >= 0 && x < size as isize && y >= 0 && y < size as isize {
                let d = dx.abs().max(dy.abs());
                let dark = d != 2 && d != 4;
                set_func(size, x as usize, y as usize, dark, grid, func);
            }
        }
    }
}

fn draw_alignment(size: usize, cx: usize, cy: usize, grid: &mut [bool], func: &mut [bool]) {
    for dy in -2isize..=2 {
        for dx in -2isize..=2 {
            let d = dx.abs().max(dy.abs());
            set_func(size, (cx as isize + dx) as usize, (cy as isize + dy) as usize, d != 1, grid, func);
        }
    }
}

fn draw_function_patterns(ver: usize, align: &[usize], size: usize, grid: &mut [bool], func: &mut [bool]) {
    // Timing patterns
    for i in 0..size {
        set_func(size, 6, i, i % 2 == 0, grid, func);
        set_func(size, i, 6, i % 2 == 0, grid, func);
    }
    // Finder patterns
    draw_finder(size, 3, 3, grid, func);
    draw_finder(size, size - 4, 3, grid, func);
    draw_finder(size, 3, size - 4, grid, func);
    // Alignment patterns
    for &ay in align {
        for &ax in align {
            let near_finder = (ax == 6 && ay == 6)
                || (ax == 6 && ay == size - 7)
                || (ax == size - 7 && ay == 6);
            if !near_finder {
                draw_alignment(size, ax, ay, grid, func);
            }
        }
    }
    // Reserve format info areas (filled per mask later)
    for i in 0..=8 {
        if i != 6 {
            set_func(size, 8, i, false, grid, func);
            set_func(size, i, 8, false, grid, func);
        }
    }
    for i in 0..8 {
        set_func(size, size - 1 - i, 8, false, grid, func);
        set_func(size, 8, size - 1 - i, false, grid, func);
    }
    // Dark module
    set_func(size, 8, size - 8, true, grid, func);

    // Version info for v >= 7 (18 bits BCH)
    if ver >= 7 {
        let mut rem = ver as u32;
        for _ in 0..12 {
            rem = (rem << 1) ^ ((rem >> 11) * 0x1F25);
        }
        let bits = ((ver as u32) << 12) | rem;
        for i in 0..18 {
            let dark = ((bits >> i) & 1) != 0;
            let a = size - 11 + i % 3;
            let b = i / 3;
            set_func(size, a, b, dark, grid, func);
            set_func(size, b, a, dark, grid, func);
        }
    }
}

fn draw_format_bits(size: usize, mask: u8, grid: &mut [bool]) {
    // ECC Level M = format indicator 0b00
    let data = u32::from(mask);
    let mut rem = data;
    for _ in 0..10 {
        rem = (rem << 1) ^ ((rem >> 9) * 0x537);
    }
    let bits = ((data << 10) | rem) ^ 0x5412;
    let bit = |i: usize| ((bits >> i) & 1) != 0;

    for i in 0..=5 {
        grid[i * size + 8] = bit(i);
    }
    grid[7 * size + 8] = bit(6);
    grid[8 * size + 8] = bit(7);
    grid[8 * size + 7] = bit(8);
    for i in 9..15 {
        grid[8 * size + (14 - i)] = bit(i);
    }
    for i in 0..8 {
        grid[8 * size + (size - 1 - i)] = bit(i);
    }
    for i in 8..15 {
        grid[(size - 15 + i) * size + 8] = bit(i);
    }
    grid[(size - 8) * size + 8] = true;
}

fn draw_codewords(size: usize, codewords: &[u8], grid: &mut [bool], func: &[bool]) {
    let mut bit_idx = 0usize;
    let total_bits = codewords.len() * 8;
    let mut right = (size - 1) as isize;
    while right >= 1 {
        if right == 6 {
            right = 5;
        }
        let upward = (((right + 1) / 2) & 1) == 0;
        for step in 0..size {
            let y = if upward { size - 1 - step } else { step };
            for dx in 0..2 {
                let x = (right - dx) as usize;
                if !func[y * size + x] && bit_idx < total_bits {
                    let b = (codewords[bit_idx / 8] >> (7 - (bit_idx % 8))) & 1;
                    grid[y * size + x] = b != 0;
                    bit_idx += 1;
                }
            }
        }
        right -= 2;
    }
}

fn apply_mask(size: usize, mask: u8, grid: &mut [bool], func: &[bool]) {
    for y in 0..size {
        for x in 0..size {
            if func[y * size + x] {
                continue;
            }
            let flip = match mask {
                0 => (x + y).is_multiple_of(2),
                1 => y.is_multiple_of(2),
                2 => x.is_multiple_of(3),
                3 => (x + y).is_multiple_of(3),
                4 => (x / 3 + y / 2).is_multiple_of(2),
                5 => (x * y) % 2 + (x * y) % 3 == 0,
                6 => ((x * y) % 2 + (x * y) % 3).is_multiple_of(2),
                _ => ((x + y) % 2 + (x * y) % 3).is_multiple_of(2),
            };
            if flip {
                grid[y * size + x] = !grid[y * size + x];
            }
        }
    }
}

fn penalty_score(size: usize, grid: &[bool]) -> u32 {
    let mut score = 0u32;
    // Rule 1: runs of 5+ same-colored modules in rows and columns
    for y in 0..size {
        let mut run_c = grid[y * size];
        let mut run_len = 1u32;
        for x in 1..size {
            let c = grid[y * size + x];
            if c == run_c {
                run_len += 1;
            } else {
                if run_len >= 5 {
                    score += run_len - 2;
                }
                run_c = c;
                run_len = 1;
            }
        }
        if run_len >= 5 {
            score += run_len - 2;
        }
    }
    for x in 0..size {
        let mut run_c = grid[x];
        let mut run_len = 1u32;
        for y in 1..size {
            let c = grid[y * size + x];
            if c == run_c {
                run_len += 1;
            } else {
                if run_len >= 5 {
                    score += run_len - 2;
                }
                run_c = c;
                run_len = 1;
            }
        }
        if run_len >= 5 {
            score += run_len - 2;
        }
    }
    // Rule 2: 2x2 blocks of same color
    for y in 0..size - 1 {
        for x in 0..size - 1 {
            let c = grid[y * size + x];
            if c == grid[y * size + x + 1] && c == grid[(y + 1) * size + x] && c == grid[(y + 1) * size + x + 1] {
                score += 3;
            }
        }
    }
    // Rule 4: dark/light balance
    let dark = grid.iter().filter(|&&b| b).count();
    let pct = (dark * 100) / (size * size);
    score += ((pct as i32 - 50).unsigned_abs() / 5) * 10;
    score
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_invite_urls() {
        let qr = encode("https://oviora.tr/davet/ABCD1234").expect("v3 qr");
        assert!(qr.size >= 25);
        // Top-left finder corners are dark, inner ring is light, center 3x3 is dark
        assert!(qr.get(0, 0));
        assert!(!qr.get(1, 1));
        assert!(qr.get(3, 3));
        assert!(qr.get(8, qr.size - 8)); // dark module

        // Longer URL picks higher version cleanly (v7+ includes version info)
        let long = encode(&format!("https://oviora.tr/davet/{}", "A".repeat(130))).expect("v7+ qr");
        assert!(long.size >= 45);
        assert!(encode("").is_none());
    }
}
