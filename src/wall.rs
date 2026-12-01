//! The wall's shape and rules: its size, its chunks, its colors and what a valid paint is.

use serde::Deserialize;

/// The wall is `SIZE` pixels on each side.
pub const SIZE: i32 = 256;
/// Each chunk is `CHUNK` pixels on each side, and is read as one query.
pub const CHUNK: i32 = 32;
/// Chunks along one side of the wall.
pub const CHUNKS_PER_SIDE: i32 = SIZE / CHUNK;
/// Chunks on the whole wall.
pub const CHUNK_COUNT: i32 = CHUNKS_PER_SIDE * CHUNKS_PER_SIDE;
/// Colors in the palette; a color is an index into it.
pub const COLORS: i32 = 16;
/// The longest painter name allowed.
pub const MAX_NAME: usize = 20;

/// The chunk that holds pixel (x, y), numbered row by row from the top left.
pub fn chunk_of(x: i32, y: i32) -> i32 {
    (y / CHUNK) * CHUNKS_PER_SIDE + x / CHUNK
}

/// Where pixel (x, y) sits inside its chunk, row by row.
pub fn index_in_chunk(x: i32, y: i32) -> i32 {
    (y % CHUNK) * CHUNK + x % CHUNK
}

/// A name is 1 to 20 letters, digits, `-` or `_`.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// One pixel someone wants to paint.
#[derive(Debug, Clone, Deserialize)]
pub struct Paint {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub color: i32,
}

impl Paint {
    /// The chunk the paint lands in, or why the paint is not allowed.
    pub fn check(&self) -> Result<i32, String> {
        if !valid_name(&self.name) {
            return Err(format!("a name is 1 to {MAX_NAME} letters, digits, - or _"));
        }
        if !(0..SIZE).contains(&self.x) || !(0..SIZE).contains(&self.y) {
            return Err(format!("x and y must be between 0 and {}", SIZE - 1));
        }
        if !(0..COLORS).contains(&self.color) {
            return Err(format!("color must be between 0 and {}", COLORS - 1));
        }
        Ok(chunk_of(self.x, self.y))
    }
}

/// A short fingerprint of a chunk's pixels, so a client can skip chunks it already has.
pub fn version(pixels: &[(i32, i32)]) -> String {
    let mut sorted = pixels.to_vec();
    sorted.sort_unstable();
    // FNV-1a over the sorted (index, color) pairs.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for (index, color) in sorted {
        for byte in index.to_be_bytes().into_iter().chain(color.to_be_bytes()) {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    }
    format!("{hash:016x}")
}

/// Parses a client's `ids` list, such as `0.ab12,1.,7.ff00`: chunk ids, each with the version it already has.
pub fn parse_have(list: &str) -> Result<Vec<(i32, String)>, String> {
    let mut have = Vec::new();
    for item in list.split(',').filter(|item| !item.is_empty()) {
        let (id, version) = item.split_once('.').unwrap_or((item, ""));
        let id: i32 = id.parse().map_err(|_| format!("{id:?} is not a chunk id"))?;
        if !(0..CHUNK_COUNT).contains(&id) {
            return Err(format!("chunk {id} is off the wall"));
        }
        if !have.iter().any(|(seen, _)| *seen == id) {
            have.push((id, version.to_owned()));
        }
    }
    if have.len() > CHUNK_COUNT as usize {
        return Err("too many chunks".to_owned());
    }
    Ok(have)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paint(name: &str, x: i32, y: i32, color: i32) -> Paint {
        Paint { name: name.to_owned(), x, y, color }
    }

    /// Chunks are numbered row by row, and the corners land where expected.
    #[test]
    fn chunks_cover_the_wall_row_by_row() {
        assert_eq!(chunk_of(0, 0), 0);
        assert_eq!(chunk_of(31, 31), 0);
        assert_eq!(chunk_of(32, 0), 1);
        assert_eq!(chunk_of(0, 32), CHUNKS_PER_SIDE);
        assert_eq!(chunk_of(SIZE - 1, SIZE - 1), CHUNK_COUNT - 1);
        assert_eq!(index_in_chunk(33, 34), 2 * CHUNK + 1);
    }

    /// Every pixel of the wall maps to exactly one (chunk, index) pair.
    #[test]
    fn every_pixel_has_its_own_place() {
        let mut seen = std::collections::HashSet::new();
        for y in 0..SIZE {
            for x in 0..SIZE {
                assert!(seen.insert((chunk_of(x, y), index_in_chunk(x, y))));
            }
        }
        assert_eq!(seen.len(), (SIZE * SIZE) as usize);
    }

    /// Names, coordinates and colors outside the rules are refused.
    #[test]
    fn a_paint_is_checked() {
        assert_eq!(paint("ada", 40, 0, 3).check(), Ok(1));
        assert!(paint("", 0, 0, 0).check().is_err());
        assert!(paint("has space", 0, 0, 0).check().is_err());
        assert!(paint(&"a".repeat(21), 0, 0, 0).check().is_err());
        assert!(paint("ada", SIZE, 0, 0).check().is_err());
        assert!(paint("ada", 0, -1, 0).check().is_err());
        assert!(paint("ada", 0, 0, COLORS).check().is_err());
    }

    /// The version ignores row order but changes with any pixel.
    #[test]
    fn versions_follow_content_not_order() {
        let a = version(&[(1, 2), (3, 4)]);
        assert_eq!(a, version(&[(3, 4), (1, 2)]));
        assert_ne!(a, version(&[(1, 2), (3, 5)]));
        assert_ne!(version(&[]), a);
    }

    /// The `ids` list parses ids with and without versions, drops repeats and refuses bad ids.
    #[test]
    fn have_lists_parse() {
        let have = parse_have("0.ab,1.,2,2.cd").unwrap();
        assert_eq!(have, vec![(0, "ab".into()), (1, "".into()), (2, "".into())]);
        assert!(parse_have("").unwrap().is_empty());
        assert!(parse_have("x.ab").is_err());
        assert!(parse_have(&format!("{CHUNK_COUNT}.")).is_err());
    }
}
