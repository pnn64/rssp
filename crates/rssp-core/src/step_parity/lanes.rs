// Eight words side by side: an AVX2 vector, two 128-bit vectors where those are
// always there, or a plain array.
//
// Solvers written over `Lanes` compile for each. Words hold integers, the bits of
// an `f32`, or masks with all bits set or none. Costs are nonnegative, so their
// bits order and compare as they do.

pub(super) const LANES: usize = 8;
pub(super) type Words = [u32; LANES];

pub(super) trait Lanes: Copy {
    fn load(words: &Words) -> Self;
    fn store(self) -> Words;
    fn splat(word: u32) -> Self;
    fn and(self, other: Self) -> Self;
    fn or(self, other: Self) -> Self;
    fn xor(self, other: Self) -> Self;
    /// The bits not in `mask`.
    fn without(self, mask: Self) -> Self;
    fn shift_up<const BITS: i32>(self) -> Self;
    fn shift_down(self, bits: u32) -> Self;
    /// Adds integers, wrapping around.
    fn plus(self, other: Self) -> Self;
    /// Masks of the lanes that are equal, and of the bytes that are zero.
    fn equals(self, other: Self) -> Self;
    fn is_zero_bytes(self) -> Self;
    /// One bit for each lane of a mask.
    fn mask_bits(self) -> u32;

    fn add(self, other: Self) -> Self;
    fn sub(self, other: Self) -> Self;
    fn mul(self, other: Self) -> Self;
    fn div(self, other: Self) -> Self;
    /// The lower of two costs.
    fn min(self, other: Self) -> Self;
    /// The lowest cost of each half, in all of its lanes.
    fn lowest(self) -> Self;
    /// As `min` and `lowest`, for any integers.
    fn least(self, other: Self) -> Self;
    fn least_of_half(self) -> Self;
    fn swap_halves(self) -> Self;
    /// Four quotients, in both halves.
    fn quotients(dividends: &[f32; 4], divisor: f32) -> Self;

    /// Broadcasts lane `lane % 4` of each 128-bit half across that half.
    #[inline(always)]
    fn splat_lane(self, lane: usize) -> Self {
        let words = self.store();
        let lo = words[lane % 4];
        let hi = words[4 + lane % 4];
        Self::load(&[lo, lo, lo, lo, hi, hi, hi, hi])
    }

    /// Broadcasts lane `lane % 8` across all eight lanes.
    #[inline(always)]
    fn splat_lane8(self, lane: usize) -> Self {
        Self::splat(self.store()[lane % LANES])
    }

    /// Words of a table by the lowest two bits of each lane.
    fn pick(self, table: &[u32; 4]) -> Self;
    /// Double words of these lanes above those of others.
    fn above(self, low: Self) -> [u64; LANES];
    /// Both words of the table entry at each lane, taken modulo its length. Only the first
    /// `WIDTH` lanes are needed, or all if that is zero.
    fn look_up<const N: usize, const WIDTH: usize>(self, table: &[[u32; 2]; N]) -> (Self, Self);

    /// Words of two tables, one after the other, by index.
    #[inline(always)]
    fn gather(indexes: &[u8; LANES], tables: [&[u32; 4]; 2]) -> Self {
        Self::load(&indexes.map(|index| tables[usize::from(index) / 4 % 2][usize::from(index) % 4]))
    }

    #[inline(always)]
    fn splat_cost(cost: f32) -> Self {
        Self::splat(cost.to_bits())
    }

    #[inline(always)]
    fn is_zero(self) -> Self {
        self.equals(Self::splat(0))
    }

    /// This, or `other` in the lanes of `mask`.
    #[inline(always)]
    fn or_else(self, mask: Self, other: Self) -> Self {
        self.without(mask).or(other.and(mask))
    }
}

type Quad = [u32; 4];

/// What `Lanes` needs of four words.
pub(super) trait Four: Copy {
    fn load(words: &Quad) -> Self;
    fn store(self) -> Quad;
    fn splat(word: u32) -> Self;
    fn and(self, other: Self) -> Self;
    fn or(self, other: Self) -> Self;
    fn xor(self, other: Self) -> Self;
    fn without(self, mask: Self) -> Self;
    fn shift_up<const BITS: i32>(self) -> Self;
    fn shift_down(self, bits: u32) -> Self;
    fn plus(self, other: Self) -> Self;
    fn equals(self, other: Self) -> Self;
    fn is_zero_bytes(self) -> Self;
    fn mask_bits(self) -> u32;
    fn add(self, other: Self) -> Self;
    fn sub(self, other: Self) -> Self;
    fn mul(self, other: Self) -> Self;
    fn div(self, other: Self) -> Self;
    fn min(self, other: Self) -> Self;
    fn lowest(self) -> Self;
    fn least(self, other: Self) -> Self;
    fn least_of_all(self) -> Self;
    fn pick(self, table: &Quad) -> Self;
}

/// Two halves of four words each.
#[derive(Clone, Copy)]
pub(super) struct Halves<F>(F, F);

impl<F: Four> Halves<F> {
    #[inline(always)]
    fn map(self, f: impl Fn(F) -> F) -> Self {
        Self(f(self.0), f(self.1))
    }

    #[inline(always)]
    fn zip(self, other: Self, f: impl Fn(F, F) -> F) -> Self {
        Self(f(self.0, other.0), f(self.1, other.1))
    }
}

impl<F: Four> Lanes for Halves<F> {
    #[inline(always)]
    fn load(words: &Words) -> Self {
        let (low, high) = words.split_at(LANES / 2);
        let half = |words: &[u32]| std::array::from_fn(|lane| words[lane]);
        Self(F::load(&half(low)), F::load(&half(high)))
    }

    #[inline(always)]
    fn store(self) -> Words {
        let halves = [self.0.store(), self.1.store()];
        std::array::from_fn(|lane| halves[lane / 4][lane % 4])
    }

    #[inline(always)]
    fn splat(word: u32) -> Self {
        Self(F::splat(word), F::splat(word))
    }

    #[inline(always)]
    fn and(self, other: Self) -> Self {
        self.zip(other, F::and)
    }

    #[inline(always)]
    fn or(self, other: Self) -> Self {
        self.zip(other, F::or)
    }

    #[inline(always)]
    fn xor(self, other: Self) -> Self {
        self.zip(other, F::xor)
    }

    #[inline(always)]
    fn without(self, mask: Self) -> Self {
        self.zip(mask, F::without)
    }

    #[inline(always)]
    fn shift_up<const BITS: i32>(self) -> Self {
        self.map(F::shift_up::<BITS>)
    }

    #[inline(always)]
    fn shift_down(self, bits: u32) -> Self {
        self.map(|half| half.shift_down(bits))
    }

    #[inline(always)]
    fn plus(self, other: Self) -> Self {
        self.zip(other, F::plus)
    }

    #[inline(always)]
    fn equals(self, other: Self) -> Self {
        self.zip(other, F::equals)
    }

    #[inline(always)]
    fn is_zero_bytes(self) -> Self {
        self.map(F::is_zero_bytes)
    }

    #[inline(always)]
    fn mask_bits(self) -> u32 {
        self.0.mask_bits() | self.1.mask_bits() << 4
    }

    #[inline(always)]
    fn add(self, other: Self) -> Self {
        self.zip(other, F::add)
    }

    #[inline(always)]
    fn sub(self, other: Self) -> Self {
        self.zip(other, F::sub)
    }

    #[inline(always)]
    fn mul(self, other: Self) -> Self {
        self.zip(other, F::mul)
    }

    #[inline(always)]
    fn min(self, other: Self) -> Self {
        self.zip(other, F::min)
    }

    #[inline(always)]
    fn lowest(self) -> Self {
        self.map(F::lowest)
    }

    #[inline(always)]
    fn div(self, other: Self) -> Self {
        self.zip(other, F::div)
    }

    #[inline(always)]
    fn least(self, other: Self) -> Self {
        self.zip(other, F::least)
    }

    #[inline(always)]
    fn least_of_half(self) -> Self {
        self.map(F::least_of_all)
    }

    #[inline(always)]
    fn swap_halves(self) -> Self {
        Self(self.1, self.0)
    }

    #[inline(always)]
    fn quotients(dividends: &[f32; 4], divisor: f32) -> Self {
        let dividends = F::load(&dividends.map(f32::to_bits));
        let quotients = dividends.div(F::splat(divisor.to_bits()));
        Self(quotients, quotients)
    }

    #[inline(always)]
    fn pick(self, table: &[u32; 4]) -> Self {
        self.map(|half| half.pick(table))
    }

    #[inline(always)]
    fn above(self, low: Self) -> [u64; LANES] {
        let (low, high) = (low.store(), self.store());
        std::array::from_fn(|lane| u64::from(high[lane]) << 32 | u64::from(low[lane]))
    }

    #[inline(always)]
    fn look_up<const N: usize, const WIDTH: usize>(self, table: &[[u32; 2]; N]) -> (Self, Self) {
        let at = self.store();
        let (mut first, mut second) = ([0; LANES], [0; LANES]);
        for lane in 0..if WIDTH == 0 { LANES } else { WIDTH } {
            [first[lane], second[lane]] = table[at[lane] as usize % N];
        }
        (Self::load(&first), Self::load(&second))
    }
}

#[inline(always)]
fn zip(a: Quad, b: Quad, f: impl Fn(u32, u32) -> u32) -> Quad {
    std::array::from_fn(|lane| f(a[lane], b[lane]))
}

#[inline(always)]
fn zip_costs(a: Quad, b: Quad, f: impl Fn(f32, f32) -> f32) -> Quad {
    zip(a, b, |a, b| {
        f(f32::from_bits(a), f32::from_bits(b)).to_bits()
    })
}

impl Four for Quad {
    #[inline(always)]
    fn load(words: &Quad) -> Self {
        *words
    }

    #[inline(always)]
    fn store(self) -> Quad {
        self
    }

    #[inline(always)]
    fn splat(word: u32) -> Self {
        [word; 4]
    }

    #[inline(always)]
    fn and(self, other: Self) -> Self {
        zip(self, other, |a, b| a & b)
    }

    #[inline(always)]
    fn or(self, other: Self) -> Self {
        zip(self, other, |a, b| a | b)
    }

    #[inline(always)]
    fn xor(self, other: Self) -> Self {
        zip(self, other, |a, b| a ^ b)
    }

    #[inline(always)]
    fn without(self, mask: Self) -> Self {
        zip(self, mask, |a, b| a & !b)
    }

    #[inline(always)]
    fn shift_up<const BITS: i32>(self) -> Self {
        self.map(|word| word << BITS)
    }

    #[inline(always)]
    fn shift_down(self, bits: u32) -> Self {
        self.map(|word| word >> (bits % 32))
    }

    #[inline(always)]
    fn plus(self, other: Self) -> Self {
        zip(self, other, u32::wrapping_add)
    }

    #[inline(always)]
    fn equals(self, other: Self) -> Self {
        zip(self, other, |a, b| u32::from(a == b).wrapping_neg())
    }

    #[inline(always)]
    fn is_zero_bytes(self) -> Self {
        // The high bit of each byte is set if any of its bits are.
        self.map(|word| {
            let any = (((word & 0x7f7f_7f7f) + 0x7f7f_7f7f) | word) >> 7 & 0x0101_0101;
            !(any * 0xff)
        })
    }

    #[inline(always)]
    fn mask_bits(self) -> u32 {
        self[0] & 1 | self[1] & 2 | self[2] & 4 | self[3] & 8
    }

    #[inline(always)]
    fn add(self, other: Self) -> Self {
        zip_costs(self, other, |a, b| a + b)
    }

    #[inline(always)]
    fn sub(self, other: Self) -> Self {
        zip_costs(self, other, |a, b| a - b)
    }

    #[inline(always)]
    fn mul(self, other: Self) -> Self {
        zip_costs(self, other, |a, b| a * b)
    }

    #[inline(always)]
    fn div(self, other: Self) -> Self {
        zip_costs(self, other, |a, b| a / b)
    }

    #[inline(always)]
    fn min(self, other: Self) -> Self {
        zip(self, other, u32::min)
    }

    #[inline(always)]
    fn lowest(self) -> Self {
        [self[0].min(self[1]).min(self[2].min(self[3])); 4]
    }

    #[inline(always)]
    fn least(self, other: Self) -> Self {
        Four::min(self, other)
    }

    #[inline(always)]
    fn least_of_all(self) -> Self {
        self.lowest()
    }

    #[inline(always)]
    fn pick(self, table: &Quad) -> Self {
        self.map(|index| table[index as usize % 4])
    }
}

#[cfg(all(
    any(target_arch = "x86", target_arch = "x86_64"),
    target_feature = "sse2"
))]
mod sse2 {
    #[cfg(target_arch = "x86")]
    use std::arch::x86 as simd;
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64 as simd;

    use super::{Four, Quad};
    use simd::{
        __m128, __m128i, _mm_add_epi32, _mm_add_ps, _mm_and_si128, _mm_andnot_si128,
        _mm_castps_si128, _mm_castsi128_ps, _mm_cmpeq_epi8, _mm_cmpeq_epi32, _mm_cmpgt_epi32,
        _mm_cvtsi32_si128, _mm_div_ps, _mm_loadu_si128, _mm_min_ps, _mm_movemask_ps, _mm_mul_ps,
        _mm_or_si128, _mm_set1_epi32, _mm_setzero_si128, _mm_shuffle_epi32, _mm_slli_epi32,
        _mm_srl_epi32, _mm_storeu_si128, _mm_sub_ps, _mm_xor_si128,
    };

    #[derive(Clone, Copy)]
    pub struct Vector(__m128i);

    impl Vector {
        #[inline(always)]
        fn costs(self) -> __m128 {
            // SAFETY: as below.
            unsafe { _mm_castsi128_ps(self.0) }
        }

        #[inline(always)]
        fn of_costs(costs: __m128) -> Self {
            // SAFETY: as below.
            Self(unsafe { _mm_castps_si128(costs) })
        }
    }

    // SAFETY: throughout, SSE2 is enabled for the whole build, and loads and stores
    // cover one whole array.
    impl Four for Vector {
        #[inline(always)]
        fn load(words: &Quad) -> Self {
            Self(unsafe { _mm_loadu_si128(words.as_ptr().cast()) })
        }

        #[inline(always)]
        fn store(self) -> Quad {
            let mut words = [0; 4];
            unsafe { _mm_storeu_si128(words.as_mut_ptr().cast(), self.0) };
            words
        }

        #[inline(always)]
        fn splat(word: u32) -> Self {
            Self(unsafe { _mm_set1_epi32(word.cast_signed()) })
        }

        #[inline(always)]
        fn and(self, other: Self) -> Self {
            Self(unsafe { _mm_and_si128(self.0, other.0) })
        }

        #[inline(always)]
        fn or(self, other: Self) -> Self {
            Self(unsafe { _mm_or_si128(self.0, other.0) })
        }

        #[inline(always)]
        fn xor(self, other: Self) -> Self {
            Self(unsafe { _mm_xor_si128(self.0, other.0) })
        }

        #[inline(always)]
        fn without(self, mask: Self) -> Self {
            Self(unsafe { _mm_andnot_si128(mask.0, self.0) })
        }

        #[inline(always)]
        fn shift_up<const BITS: i32>(self) -> Self {
            Self(unsafe { _mm_slli_epi32::<BITS>(self.0) })
        }

        #[inline(always)]
        fn shift_down(self, bits: u32) -> Self {
            Self(unsafe { _mm_srl_epi32(self.0, _mm_cvtsi32_si128(bits.cast_signed())) })
        }

        #[inline(always)]
        fn plus(self, other: Self) -> Self {
            Self(unsafe { _mm_add_epi32(self.0, other.0) })
        }

        #[inline(always)]
        fn equals(self, other: Self) -> Self {
            Self(unsafe { _mm_cmpeq_epi32(self.0, other.0) })
        }

        #[inline(always)]
        fn is_zero_bytes(self) -> Self {
            Self(unsafe { _mm_cmpeq_epi8(self.0, _mm_setzero_si128()) })
        }

        #[inline(always)]
        fn mask_bits(self) -> u32 {
            unsafe { _mm_movemask_ps(self.costs()) }.cast_unsigned()
        }

        #[inline(always)]
        fn add(self, other: Self) -> Self {
            Self::of_costs(unsafe { _mm_add_ps(self.costs(), other.costs()) })
        }

        #[inline(always)]
        fn sub(self, other: Self) -> Self {
            Self::of_costs(unsafe { _mm_sub_ps(self.costs(), other.costs()) })
        }

        #[inline(always)]
        fn mul(self, other: Self) -> Self {
            Self::of_costs(unsafe { _mm_mul_ps(self.costs(), other.costs()) })
        }

        #[inline(always)]
        fn div(self, other: Self) -> Self {
            Self::of_costs(unsafe { _mm_div_ps(self.costs(), other.costs()) })
        }

        #[inline(always)]
        fn min(self, other: Self) -> Self {
            Self::of_costs(unsafe { _mm_min_ps(self.costs(), other.costs()) })
        }

        #[inline(always)]
        fn lowest(self) -> Self {
            let pairs = self.min(Self(unsafe { _mm_shuffle_epi32::<0b01_00_11_10>(self.0) }));
            pairs.min(Self(unsafe { _mm_shuffle_epi32::<0b10_11_00_01>(pairs.0) }))
        }

        // Without a minimum for them, unsigned words are compared as signed ones.
        #[inline(always)]
        fn least(self, other: Self) -> Self {
            let flip = Self::splat(1 << 31);
            let (a, b) = (self.xor(flip), other.xor(flip));
            let is_greater = Self(unsafe { _mm_cmpgt_epi32(a.0, b.0) });
            self.without(is_greater).or(other.and(is_greater))
        }

        #[inline(always)]
        fn least_of_all(self) -> Self {
            let pairs = self.least(Self(unsafe { _mm_shuffle_epi32::<0b01_00_11_10>(self.0) }));
            pairs.least(Self(unsafe { _mm_shuffle_epi32::<0b10_11_00_01>(pairs.0) }))
        }

        // Without a variable shuffle, each table entry goes to the lanes naming it.
        #[inline(always)]
        fn pick(self, table: &Quad) -> Self {
            let index = self.and(Self::splat(3));
            let entry =
                |at: u32| Self::splat(table[at as usize % 4]).and(index.equals(Self::splat(at)));
            entry(0).or(entry(1)).or(entry(2).or(entry(3)))
        }
    }
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
mod neon {
    use super::{Four, Quad};
    use std::arch::aarch64::{
        float32x4_t, uint32x4_t, vaddq_f32, vaddq_u32, vaddvq_u32, vandq_u32, vbicq_u32, vceqq_u32,
        vceqzq_u8, vdivq_f32, vdupq_n_s32, vdupq_n_u32, veorq_u32, vld1q_u32, vminq_u32,
        vminvq_u32, vmulq_f32, vorrq_u32, vreinterpretq_f32_u32, vreinterpretq_u8_u32,
        vreinterpretq_u32_f32, vreinterpretq_u32_u8, vshlq_n_u32, vshlq_u32, vst1q_u32, vsubq_f32,
    };

    #[derive(Clone, Copy)]
    pub struct Vector(uint32x4_t);

    impl Vector {
        #[inline(always)]
        fn costs(self) -> float32x4_t {
            // SAFETY: as below.
            unsafe { vreinterpretq_f32_u32(self.0) }
        }

        #[inline(always)]
        fn of_costs(costs: float32x4_t) -> Self {
            // SAFETY: as below.
            Self(unsafe { vreinterpretq_u32_f32(costs) })
        }
    }

    // SAFETY: throughout, NEON is enabled for the whole build, and loads and stores
    // cover one whole array.
    impl Four for Vector {
        #[inline(always)]
        fn load(words: &Quad) -> Self {
            Self(unsafe { vld1q_u32(words.as_ptr()) })
        }

        #[inline(always)]
        fn store(self) -> Quad {
            let mut words = [0; 4];
            unsafe { vst1q_u32(words.as_mut_ptr(), self.0) };
            words
        }

        #[inline(always)]
        fn splat(word: u32) -> Self {
            Self(unsafe { vdupq_n_u32(word) })
        }

        #[inline(always)]
        fn and(self, other: Self) -> Self {
            Self(unsafe { vandq_u32(self.0, other.0) })
        }

        #[inline(always)]
        fn or(self, other: Self) -> Self {
            Self(unsafe { vorrq_u32(self.0, other.0) })
        }

        #[inline(always)]
        fn xor(self, other: Self) -> Self {
            Self(unsafe { veorq_u32(self.0, other.0) })
        }

        #[inline(always)]
        fn without(self, mask: Self) -> Self {
            Self(unsafe { vbicq_u32(self.0, mask.0) })
        }

        #[inline(always)]
        fn shift_up<const BITS: i32>(self) -> Self {
            Self(unsafe { vshlq_n_u32::<BITS>(self.0) })
        }

        #[inline(always)]
        fn shift_down(self, bits: u32) -> Self {
            // Shifting by a negative count shifts right.
            Self(unsafe { vshlq_u32(self.0, vdupq_n_s32(-bits.cast_signed())) })
        }

        #[inline(always)]
        fn plus(self, other: Self) -> Self {
            Self(unsafe { vaddq_u32(self.0, other.0) })
        }

        #[inline(always)]
        fn equals(self, other: Self) -> Self {
            Self(unsafe { vceqq_u32(self.0, other.0) })
        }

        #[inline(always)]
        fn is_zero_bytes(self) -> Self {
            Self(unsafe { vreinterpretq_u32_u8(vceqzq_u8(vreinterpretq_u8_u32(self.0))) })
        }

        #[inline(always)]
        fn mask_bits(self) -> u32 {
            unsafe { vaddvq_u32(self.and(Self::load(&[1, 2, 4, 8])).0) }
        }

        #[inline(always)]
        fn add(self, other: Self) -> Self {
            Self::of_costs(unsafe { vaddq_f32(self.costs(), other.costs()) })
        }

        #[inline(always)]
        fn sub(self, other: Self) -> Self {
            Self::of_costs(unsafe { vsubq_f32(self.costs(), other.costs()) })
        }

        #[inline(always)]
        fn mul(self, other: Self) -> Self {
            Self::of_costs(unsafe { vmulq_f32(self.costs(), other.costs()) })
        }

        #[inline(always)]
        fn div(self, other: Self) -> Self {
            Self::of_costs(unsafe { vdivq_f32(self.costs(), other.costs()) })
        }

        #[inline(always)]
        fn min(self, other: Self) -> Self {
            Self(unsafe { vminq_u32(self.0, other.0) })
        }

        #[inline(always)]
        fn lowest(self) -> Self {
            Self::splat(unsafe { vminvq_u32(self.0) })
        }

        #[inline(always)]
        fn least(self, other: Self) -> Self {
            self.min(other)
        }

        #[inline(always)]
        fn least_of_all(self) -> Self {
            self.lowest()
        }

        // As for SSE2.
        #[inline(always)]
        fn pick(self, table: &Quad) -> Self {
            let index = self.and(Self::splat(3));
            let entry =
                |at: u32| Self::splat(table[at as usize % 4]).and(index.equals(Self::splat(at)));
            entry(0).or(entry(1)).or(entry(2).or(entry(3)))
        }
    }
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
mod avx2 {
    #[cfg(target_arch = "x86")]
    use std::arch::x86 as simd;
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64 as simd;

    use super::{LANES, Lanes, Words};
    use simd::{
        __m256, __m256i, _mm_castps_si128, _mm_cvtsi32_si128, _mm_div_ps, _mm_loadl_epi64,
        _mm_loadu_ps, _mm_loadu_si128, _mm_set1_ps, _mm_setzero_si128, _mm_unpacklo_epi64,
        _mm256_add_epi32, _mm256_add_ps, _mm256_and_si256, _mm256_andnot_si256, _mm256_blendv_epi8,
        _mm256_broadcastsi128_si256, _mm256_castps_si256, _mm256_castsi128_si256,
        _mm256_castsi256_ps, _mm256_cmpeq_epi8, _mm256_cmpeq_epi32, _mm256_cvtepu8_epi32,
        _mm256_div_ps, _mm256_inserti128_si256, _mm256_loadu_si256, _mm256_min_epu32,
        _mm256_movemask_ps, _mm256_mul_ps, _mm256_or_si256, _mm256_permute2x128_si256,
        _mm256_permutevar_ps, _mm256_permutevar8x32_epi32, _mm256_set1_epi32, _mm256_setzero_si256,
        _mm256_shuffle_epi32, _mm256_shuffle_ps, _mm256_slli_epi32, _mm256_srl_epi32,
        _mm256_storeu_si256, _mm256_sub_ps, _mm256_unpackhi_epi32, _mm256_unpacklo_epi32,
        _mm256_xor_si256, _mm256_zextsi128_si256,
    };

    /// Only for functions compiled with AVX2.
    #[derive(Clone, Copy)]
    pub struct Wide(__m256i);

    impl Wide {
        #[inline(always)]
        fn costs(self) -> __m256 {
            // SAFETY: as below.
            unsafe { _mm256_castsi256_ps(self.0) }
        }

        #[inline(always)]
        fn of_costs(costs: __m256) -> Self {
            // SAFETY: as below.
            Self(unsafe { _mm256_castps_si256(costs) })
        }
    }

    // SAFETY: throughout, the caller has AVX2, and loads and stores cover one whole
    // array or table entry.
    impl Lanes for Wide {
        #[inline(always)]
        fn load(words: &Words) -> Self {
            Self(unsafe { _mm256_loadu_si256(words.as_ptr().cast()) })
        }

        #[inline(always)]
        fn store(self) -> Words {
            let mut words = [0; LANES];
            unsafe { _mm256_storeu_si256(words.as_mut_ptr().cast(), self.0) };
            words
        }

        #[inline(always)]
        fn splat(word: u32) -> Self {
            Self(unsafe { _mm256_set1_epi32(word.cast_signed()) })
        }

        #[inline(always)]
        fn and(self, other: Self) -> Self {
            Self(unsafe { _mm256_and_si256(self.0, other.0) })
        }

        #[inline(always)]
        fn or(self, other: Self) -> Self {
            Self(unsafe { _mm256_or_si256(self.0, other.0) })
        }

        #[inline(always)]
        fn xor(self, other: Self) -> Self {
            Self(unsafe { _mm256_xor_si256(self.0, other.0) })
        }

        #[inline(always)]
        fn without(self, mask: Self) -> Self {
            Self(unsafe { _mm256_andnot_si256(mask.0, self.0) })
        }

        #[inline(always)]
        fn shift_up<const BITS: i32>(self) -> Self {
            Self(unsafe { _mm256_slli_epi32::<BITS>(self.0) })
        }

        #[inline(always)]
        fn shift_down(self, bits: u32) -> Self {
            Self(unsafe { _mm256_srl_epi32(self.0, _mm_cvtsi32_si128(bits.cast_signed())) })
        }

        #[inline(always)]
        fn plus(self, other: Self) -> Self {
            Self(unsafe { _mm256_add_epi32(self.0, other.0) })
        }

        #[inline(always)]
        fn equals(self, other: Self) -> Self {
            Self(unsafe { _mm256_cmpeq_epi32(self.0, other.0) })
        }

        #[inline(always)]
        fn is_zero_bytes(self) -> Self {
            Self(unsafe { _mm256_cmpeq_epi8(self.0, _mm256_setzero_si256()) })
        }

        #[inline(always)]
        fn mask_bits(self) -> u32 {
            unsafe { _mm256_movemask_ps(self.costs()) }.cast_unsigned()
        }

        #[inline(always)]
        fn add(self, other: Self) -> Self {
            Self::of_costs(unsafe { _mm256_add_ps(self.costs(), other.costs()) })
        }

        #[inline(always)]
        fn sub(self, other: Self) -> Self {
            Self::of_costs(unsafe { _mm256_sub_ps(self.costs(), other.costs()) })
        }

        #[inline(always)]
        fn mul(self, other: Self) -> Self {
            Self::of_costs(unsafe { _mm256_mul_ps(self.costs(), other.costs()) })
        }

        #[inline(always)]
        fn div(self, other: Self) -> Self {
            Self::of_costs(unsafe { _mm256_div_ps(self.costs(), other.costs()) })
        }

        #[inline(always)]
        fn min(self, other: Self) -> Self {
            Self(unsafe { _mm256_min_epu32(self.0, other.0) })
        }

        #[inline(always)]
        fn lowest(self) -> Self {
            let pairs = self.min(Self(unsafe {
                _mm256_shuffle_epi32::<0b01_00_11_10>(self.0)
            }));
            pairs.min(Self(unsafe {
                _mm256_shuffle_epi32::<0b10_11_00_01>(pairs.0)
            }))
        }

        #[inline(always)]
        fn least(self, other: Self) -> Self {
            self.min(other)
        }

        #[inline(always)]
        fn least_of_half(self) -> Self {
            self.lowest()
        }

        #[inline(always)]
        fn swap_halves(self) -> Self {
            Self(unsafe { _mm256_permute2x128_si256::<0x01>(self.0, self.0) })
        }

        #[inline(always)]
        fn quotients(dividends: &[f32; 4], divisor: f32) -> Self {
            Self(unsafe {
                let quotients = _mm_div_ps(_mm_loadu_ps(dividends.as_ptr()), _mm_set1_ps(divisor));
                _mm256_broadcastsi128_si256(_mm_castps_si128(quotients))
            })
        }

        #[inline(always)]
        fn splat_lane(self, lane: usize) -> Self {
            Self(unsafe {
                let idx = _mm256_set1_epi32((lane % 4) as i32);
                _mm256_castps_si256(_mm256_permutevar_ps(self.costs(), idx))
            })
        }

        #[inline(always)]
        fn splat_lane8(self, lane: usize) -> Self {
            Self(unsafe {
                let idx = _mm256_set1_epi32((lane % LANES) as i32);
                _mm256_permutevar8x32_epi32(self.0, idx)
            })
        }

        #[inline(always)]
        fn or_else(self, mask: Self, other: Self) -> Self {
            Self(unsafe { _mm256_blendv_epi8(self.0, other.0, mask.0) })
        }

        #[inline(always)]
        fn pick(self, table: &[u32; 4]) -> Self {
            Self(unsafe {
                let table = _mm256_broadcastsi128_si256(_mm_loadu_si128(table.as_ptr().cast()));
                _mm256_castps_si256(_mm256_permutevar_ps(_mm256_castsi256_ps(table), self.0))
            })
        }

        #[inline(always)]
        fn gather(indexes: &[u8; LANES], tables: [&[u32; 4]; 2]) -> Self {
            Self(unsafe {
                let indexes = _mm256_cvtepu8_epi32(_mm_loadl_epi64(indexes.as_ptr().cast()));
                let [low, high] = tables.map(|table| _mm_loadu_si128(table.as_ptr().cast()));
                let table = _mm256_inserti128_si256::<1>(_mm256_castsi128_si256(low), high);
                _mm256_permutevar8x32_epi32(table, indexes)
            })
        }

        #[inline(always)]
        fn above(self, low: Self) -> [u64; LANES] {
            let mut words = [0; LANES];
            let (first, second) = words.split_at_mut(LANES / 2);
            unsafe {
                let a = _mm256_unpacklo_epi32(low.0, self.0);
                let b = _mm256_unpackhi_epi32(low.0, self.0);
                let halves = _mm256_permute2x128_si256::<0x20>(a, b);
                _mm256_storeu_si256(first.as_mut_ptr().cast(), halves);
                let halves = _mm256_permute2x128_si256::<0x31>(a, b);
                _mm256_storeu_si256(second.as_mut_ptr().cast(), halves);
            }
            words
        }

        // Gather instructions do the same, but are slow on many processors.
        #[inline(always)]
        fn look_up<const N: usize, const WIDTH: usize>(
            self,
            table: &[[u32; 2]; N],
        ) -> (Self, Self) {
            let at = self.store();
            let is_needed = |lane: usize| WIDTH == 0 || lane < WIDTH;
            let pair = |lane: usize| unsafe {
                if !is_needed(lane) {
                    return _mm_setzero_si128();
                }
                let [a, b] = [at[lane], at[lane + 1]]
                    .map(|index| _mm_loadl_epi64((&raw const table[index as usize % N]).cast()));
                _mm_unpacklo_epi64(a, b)
            };
            let halves = |low: usize, high: usize| unsafe {
                if !is_needed(high) {
                    return _mm256_castsi256_ps(_mm256_zextsi128_si256(pair(low)));
                }
                let low = _mm256_castsi128_si256(pair(low));
                _mm256_castsi256_ps(_mm256_inserti128_si256::<1>(low, pair(high)))
            };
            let (a, b) = (halves(0, 4), halves(2, 6));
            (
                Self::of_costs(unsafe { _mm256_shuffle_ps::<0b10_00_10_00>(a, b) }),
                Self::of_costs(unsafe { _mm256_shuffle_ps::<0b11_01_11_01>(a, b) }),
            )
        }
    }
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
pub(super) use avx2::Wide;

/// Lanes in plain arrays, for any target.
#[allow(dead_code)] // Only used where nothing better is always there, and in tests.
pub(super) type Arrays = Halves<Quad>;

/// The best lanes that need no detection.
#[cfg(all(
    any(target_arch = "x86", target_arch = "x86_64"),
    target_feature = "sse2"
))]
pub(super) type Baseline = Halves<sse2::Vector>;
#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
pub(super) type Baseline = Halves<neon::Vector>;
#[cfg(not(any(
    all(
        any(target_arch = "x86", target_arch = "x86_64"),
        target_feature = "sse2"
    ),
    all(target_arch = "aarch64", target_feature = "neon"),
)))]
pub(super) type Baseline = Arrays;
