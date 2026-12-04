//! Reed–Solomon erasure coding over GF(256).
//!
//! This is a systematic `[data + parity, data]` maximum-distance-separable
//! code: the data shards are stored verbatim and `parity` extra shards are
//! linear combinations of them. Any `data` of the `data + parity` shards
//! reconstruct the whole set, so up to `parity` shards may be lost.
//!
//! Construction: the generator matrix is `[I | C]` where `C` is a Cauchy matrix
//! `C[i][j] = 1 / (x_i + y_j)` over GF(256), with `x_i = i` and
//! `y_j = parity + j`. Every square submatrix of a Cauchy matrix is
//! non-singular, which is exactly the condition for `[I | C]` to be MDS, so no
//! Vandermonde "systematisation" step (and no singular-submatrix surprise) is
//! needed.
//!
//! Arithmetic uses precomputed log/exp tables (primitive polynomial
//! `x^8 + x^4 + x^3 + x^2 + 1`, generator 2) plus a 64 KiB multiplication
//! table. That is slower than a SIMD library but self-contained, deterministic
//! and auditable — important for the one code path that claims to restore lost
//! bytes.

use std::fmt;
use std::sync::OnceLock;

/// `x^8 + x^4 + x^3 + x^2 + 1`, the standard GF(256) reduction polynomial.
const PRIMITIVE: u16 = 0x11d;

/// Largest number of distinct shards a GF(256) code can address.
pub const MAX_SHARDS: usize = 255;

struct Gf {
    exp: [u8; 512],
    log: [u8; 256],
}

fn gf() -> &'static Gf {
    static GF: OnceLock<Gf> = OnceLock::new();
    GF.get_or_init(|| {
        let mut exp = [0u8; 512];
        let mut log = [0u8; 256];
        let mut value: u16 = 1;
        for (index, slot) in exp.iter_mut().take(255).enumerate() {
            *slot = value as u8;
            log[value as usize] = index as u8;
            value <<= 1;
            if value & 0x100 != 0 {
                value ^= PRIMITIVE;
            }
        }
        // exp repeats with period 255, so a 512-entry table serves every index
        // that `log[a] + log[b]` can produce (at most 254 + 254).
        for index in 255..512 {
            exp[index] = exp[index - 255];
        }
        Gf { exp, log }
    })
}

#[inline]
fn add(a: u8, b: u8) -> u8 {
    a ^ b
}

#[inline]
fn mul(a: u8, b: u8) -> u8 {
    if a == 0 || b == 0 {
        return 0;
    }
    let table = gf();
    table.exp[usize::from(table.log[usize::from(a)]) + usize::from(table.log[usize::from(b)])]
}

fn inverse(a: u8) -> Option<u8> {
    if a == 0 {
        return None;
    }
    let table = gf();
    Some(table.exp[255 - usize::from(table.log[usize::from(a)])])
}

/// `coefficient × byte` lookup table, one row per possible coefficient.
fn mul_tables() -> &'static [[u8; 256]; 256] {
    static TABLES: OnceLock<Box<[[u8; 256]; 256]>> = OnceLock::new();
    TABLES.get_or_init(|| {
        let mut tables = Box::new([[0u8; 256]; 256]);
        for (coefficient, row) in tables.iter_mut().enumerate() {
            for (byte, slot) in row.iter_mut().enumerate() {
                *slot = mul(coefficient as u8, byte as u8);
            }
        }
        tables
    })
}

/// `dst ^= coefficient * src`, byte-wise.
fn xor_mul(dst: &mut [u8], src: &[u8], coefficient: u8) {
    match coefficient {
        0 => {}
        1 => {
            for (target, source) in dst.iter_mut().zip(src.iter()) {
                *target ^= *source;
            }
        }
        coefficient => {
            let table = &mul_tables()[usize::from(coefficient)];
            for (target, source) in dst.iter_mut().zip(src.iter()) {
                *target ^= table[usize::from(*source)];
            }
        }
    }
}

/// Why an encode or decode could not run. These are programming or metadata
/// errors, never disk errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RsError {
    /// Fewer than one data shard or one parity shard was requested.
    EmptyCode,
    /// `data + parity` exceeds what GF(256) can address.
    TooManyShards { data: usize, parity: usize },
    /// The caller supplied the wrong number of shards.
    ShardCount { expected: usize, got: usize },
    /// Shard lengths differ, so they cannot be combined.
    ShardLength { expected: usize, got: usize },
    /// Two survivor entries named the same shard index.
    DuplicateSurvivor(usize),
    /// A survivor index is outside `0..data + parity`.
    BadShardIndex { index: usize, total: usize },
    /// So few shards survive that reconstruction is impossible.
    NotEnoughShards { have: usize, need: usize },
    /// The reconstruction matrix was singular (should be impossible for the
    /// Cauchy construction; reported rather than panicking if it ever happens).
    Singular,
}

impl fmt::Display for RsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyCode => {
                f.write_str("a Reed-Solomon code needs at least one data and one parity shard")
            }
            Self::TooManyShards { data, parity } => write!(
                f,
                "{data} data + {parity} parity shards exceed the GF(256) limit of {MAX_SHARDS}"
            ),
            Self::ShardCount { expected, got } => {
                write!(f, "expected {expected} shards, got {got}")
            }
            Self::ShardLength { expected, got } => {
                write!(
                    f,
                    "shard length {got} does not match the chunk size {expected}"
                )
            }
            Self::DuplicateSurvivor(index) => write!(f, "shard {index} appears twice"),
            Self::BadShardIndex { index, total } => {
                write!(f, "shard index {index} is outside 0..{total}")
            }
            Self::NotEnoughShards { have, need } => {
                write!(f, "{have} shards survive; {need} are needed to reconstruct")
            }
            Self::Singular => f.write_str("the reconstruction matrix is singular"),
        }
    }
}

impl std::error::Error for RsError {}

/// A concrete Reed–Solomon code: `data` verbatim shards plus `parity` parity
/// shards.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RsCode {
    data: usize,
    parity: usize,
}

impl RsCode {
    pub fn new(data: usize, parity: usize) -> Result<Self, RsError> {
        if data == 0 || parity == 0 {
            return Err(RsError::EmptyCode);
        }
        if data + parity > MAX_SHARDS {
            return Err(RsError::TooManyShards { data, parity });
        }
        Ok(Self { data, parity })
    }

    pub fn data_shards(&self) -> usize {
        self.data
    }

    pub fn parity_shards(&self) -> usize {
        self.parity
    }

    pub fn total_shards(&self) -> usize {
        self.data + self.parity
    }

    /// `C[i][j] = 1 / (i + (parity + j))` in GF(256).
    fn cauchy(&self, row: usize, column: usize) -> u8 {
        let x = row as u8;
        let y = (self.parity + column) as u8;
        // Both operands are validated to be distinct by construction, so the
        // sum is never zero and the inverse always exists.
        inverse(add(x, y)).unwrap_or(0)
    }

    /// One row of the generator matrix `[I | C]`, as `data` coefficients.
    fn generator_row(&self, shard_index: usize) -> Vec<u8> {
        let mut row = vec![0u8; self.data];
        if shard_index < self.data {
            row[shard_index] = 1;
        } else {
            let parity_row = shard_index - self.data;
            for (column, slot) in row.iter_mut().enumerate() {
                *slot = self.cauchy(parity_row, column);
            }
        }
        row
    }

    /// Compute the parity shards for `data` equal-length data shards.
    pub fn encode(&self, data: &[Vec<u8>]) -> Result<Vec<Vec<u8>>, RsError> {
        if data.len() != self.data {
            return Err(RsError::ShardCount {
                expected: self.data,
                got: data.len(),
            });
        }
        let chunk = data.first().map_or(0, Vec::len);
        if let Some(shard) = data.iter().find(|shard| shard.len() != chunk) {
            return Err(RsError::ShardLength {
                expected: chunk,
                got: shard.len(),
            });
        }

        let mut parity = vec![vec![0u8; chunk]; self.parity];
        for (row, shard) in parity.iter_mut().enumerate() {
            for (column, source) in data.iter().enumerate() {
                let coefficient = self.cauchy(row, column);
                xor_mul(shard, source, coefficient);
            }
        }
        Ok(parity)
    }

    /// Reconstruct every data shard from `survivors`, which may mix data and
    /// parity shards in any order. `chunk` is the common shard length. Any
    /// `data` survivors suffice, so extra survivors are ignored.
    pub fn decode(
        &self,
        survivors: &[(usize, Vec<u8>)],
        chunk: usize,
    ) -> Result<Vec<Vec<u8>>, RsError> {
        if survivors.len() < self.data {
            return Err(RsError::NotEnoughShards {
                have: survivors.len(),
                need: self.data,
            });
        }
        let survivors = &survivors[..self.data];

        let mut seen = vec![false; self.total_shards()];
        for (index, bytes) in survivors {
            if *index >= self.total_shards() {
                return Err(RsError::BadShardIndex {
                    index: *index,
                    total: self.total_shards(),
                });
            }
            if std::mem::replace(&mut seen[*index], true) {
                return Err(RsError::DuplicateSurvivor(*index));
            }
            if bytes.len() != chunk {
                return Err(RsError::ShardLength {
                    expected: chunk,
                    got: bytes.len(),
                });
            }
        }

        let matrix: Vec<Vec<u8>> = survivors
            .iter()
            .map(|(index, _)| self.generator_row(*index))
            .collect();
        let inverse_matrix = invert(&matrix).ok_or(RsError::Singular)?;
        if inverse_matrix.len() != self.data {
            return Err(RsError::Singular);
        }

        let mut data = vec![vec![0u8; chunk]; self.data];
        for (column, (_, source)) in survivors.iter().enumerate() {
            for (row, target) in data.iter_mut().enumerate() {
                let coefficient = inverse_matrix[row][column];
                xor_mul(target, source, coefficient);
            }
        }
        Ok(data)
    }
}

/// Invert a square matrix over GF(256) with Gauss–Jordan elimination.
fn invert(matrix: &[Vec<u8>]) -> Option<Vec<Vec<u8>>> {
    let size = matrix.len();
    if matrix.iter().any(|row| row.len() != size) {
        return None;
    }
    let mut left = matrix.to_vec();
    let mut right = vec![vec![0u8; size]; size];
    for (index, row) in right.iter_mut().enumerate() {
        row[index] = 1;
    }

    for column in 0..size {
        let pivot = (column..size).find(|row| left[*row][column] != 0)?;
        if pivot != column {
            left.swap(column, pivot);
            right.swap(column, pivot);
        }
        let scale = inverse(left[column][column])?;
        if scale != 1 {
            for slot in left[column].iter_mut() {
                *slot = mul(*slot, scale);
            }
            for slot in right[column].iter_mut() {
                *slot = mul(*slot, scale);
            }
        }
        for row in 0..size {
            if row == column {
                continue;
            }
            let factor = left[row][column];
            if factor == 0 {
                continue;
            }
            for index in 0..size {
                let lhs = mul(left[column][index], factor);
                left[row][index] ^= lhs;
                let rhs = mul(right[column][index], factor);
                right[row][index] ^= rhs;
            }
        }
    }
    Some(right)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shard(seed: u8, len: usize) -> Vec<u8> {
        // Deterministic but not constant, so zero-filled bugs show up.
        (0..len)
            .map(|index| {
                seed.wrapping_mul(31)
                    .wrapping_add((index as u8).wrapping_mul(7))
            })
            .collect()
    }

    #[test]
    fn field_arithmetic_is_consistent() {
        for value in 1u8..=255 {
            let inverse = inverse(value).expect("non-zero has an inverse");
            assert_eq!(mul(value, inverse), 1, "value {value}");
        }
        for a in [0u8, 1, 2, 7, 128, 255] {
            assert_eq!(mul(a, 0), 0);
            assert_eq!(mul(a, 1), a);
        }
        assert_eq!(inverse(0), None);
    }

    #[test]
    fn generator_rows_are_the_cauchy_rows_plus_identity() {
        let code = RsCode::new(4, 2).expect("code");
        for index in 0..4 {
            let mut expected = vec![0u8; 4];
            expected[index] = 1;
            assert_eq!(code.generator_row(index), expected);
        }
        for row in 0..2 {
            let generated = code.generator_row(4 + row);
            for (column, slot) in generated.iter().enumerate() {
                assert_eq!(*slot, code.cauchy(row, column));
            }
        }
    }

    #[test]
    fn encode_and_decode_roundtrip() {
        let code = RsCode::new(5, 2).expect("code");
        let data: Vec<Vec<u8>> = (0..5).map(|seed| shard(seed as u8 + 1, 64)).collect();
        let parity = code.encode(&data).expect("encode");
        assert_eq!(parity.len(), 2);

        let mut all: Vec<Vec<u8>> = data.clone();
        all.extend(parity.clone());
        let survivors: Vec<(usize, Vec<u8>)> = all
            .into_iter()
            .enumerate()
            .filter(|(index, _)| *index != 1 && *index != 4)
            .collect();
        let rebuilt = code.decode(&survivors, 64).expect("decode");
        assert_eq!(rebuilt, data);
    }

    #[test]
    fn decode_from_all_parity_survivors() {
        // parity == data: the whole data vector is recoverable from parity
        // shards alone, which exercises non-identity reconstruction rows.
        let code = RsCode::new(3, 3).expect("code");
        let data: Vec<Vec<u8>> = (0..3).map(|seed| shard(seed as u8 + 10, 32)).collect();
        let parity = code.encode(&data).expect("encode");
        let survivors: Vec<(usize, Vec<u8>)> = parity
            .into_iter()
            .enumerate()
            .map(|(index, bytes)| (3 + index, bytes))
            .collect();
        let rebuilt = code.decode(&survivors, 32).expect("decode");
        assert_eq!(rebuilt, data);
    }

    #[test]
    fn two_losses_are_recoverable_and_three_are_not() {
        let code = RsCode::new(4, 2).expect("code");
        let data: Vec<Vec<u8>> = (0..4).map(|seed| shard(seed as u8 + 1, 16)).collect();
        let parity = code.encode(&data).expect("encode");
        let mut all = data.clone();
        all.extend(parity);

        let survivors: Vec<(usize, Vec<u8>)> = all
            .iter()
            .cloned()
            .enumerate()
            .filter(|(index, _)| *index != 0 && *index != 2)
            .collect();
        assert_eq!(code.decode(&survivors, 16).expect("decode"), data);

        let survivors: Vec<(usize, Vec<u8>)> = all
            .into_iter()
            .enumerate()
            .filter(|(index, _)| *index != 0 && *index != 2 && *index != 5)
            .collect();
        assert_eq!(
            code.decode(&survivors, 16),
            Err(RsError::NotEnoughShards { have: 3, need: 4 })
        );
    }

    #[test]
    fn corrupt_metadata_is_refused() {
        let code = RsCode::new(2, 2).expect("code");
        assert_eq!(RsCode::new(0, 2), Err(RsError::EmptyCode));
        assert_eq!(RsCode::new(2, 0), Err(RsError::EmptyCode));
        assert!(RsCode::new(200, 100).is_err());
        assert!(code.encode(&[vec![0u8; 4]]).is_err());
        assert!(
            code.decode(&[(0, vec![0u8; 4]), (0, vec![0u8; 4])], 4)
                .is_err()
        );
        assert!(
            code.decode(&[(9, vec![0u8; 4]), (1, vec![0u8; 4])], 4)
                .is_err()
        );
        assert!(
            code.decode(&[(0, vec![0u8; 3]), (1, vec![0u8; 4])], 4)
                .is_err()
        );
    }
}
