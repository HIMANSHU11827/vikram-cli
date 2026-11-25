//! A local, dependency-free text embedder for memory recall.
//!
//! Feature hashing into a fixed [`DIM`] space: every alphanumeric token contributes one hashed
//! feature, and every token longer than three characters also contributes its character
//! 3-grams at half weight, so "bench" and "benches" share most of their mass. Vectors are
//! L2-normalised, which makes a dot product a cosine similarity in `[0, 1]` for
//! non-negative feature counts.
//!
//! The hash is FNV-1a over the feature bytes, with no per-process seed: the same text yields the
//! same vector in every process and across runs, unlike `DefaultHasher`.

/// Bucket count of the embedding space.
pub const DIM: usize = 256;

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
const TOKEN_WEIGHT: f32 = 1.0;
const TRIGRAM_WEIGHT: f32 = 0.5;

fn fnv1a(bytes: &[u8]) -> usize {
    let mut h = FNV_OFFSET;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(FNV_PRIME);
    }
    (h % DIM as u64) as usize
}

/// Embed `text` into a `DIM`-long unit vector. Empty or featureless input (or a text whose
/// hashed features all land in buckets that cancel) yields the all-zero vector.
pub fn embed(text: &str) -> Vec<f32> {
    let mut v = vec![0.0f32; DIM];
    let lowered = text.to_lowercase();
    for token in lowered
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
    {
        v[fnv1a(token.as_bytes())] += TOKEN_WEIGHT;
        let chars: Vec<char> = token.chars().collect();
        if chars.len() > 3 {
            for window in chars.windows(3) {
                let gram: String = window.iter().collect();
                v[fnv1a(gram.as_bytes())] += TRIGRAM_WEIGHT;
            }
        }
    }
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0.0 {
        for x in &mut v {
            *x /= norm;
        }
    }
    v
}

/// Cosine similarity between two embeddings. Anything that is not a `DIM`-long pair, or has a
/// zero norm, scores `0.0` rather than producing a NaN.
pub fn cosine(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != DIM || b.len() != DIM {
        return 0.0;
    }
    let (mut dot, mut na, mut nb) = (0.0f32, 0.0f32, 0.0f32);
    for (x, y) in a.iter().zip(b) {
        dot += x * y;
        na += x * x;
        nb += y * y;
    }
    if na <= 0.0 || nb <= 0.0 {
        return 0.0;
    }
    (dot / (na.sqrt() * nb.sqrt())).clamp(-1.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn norm(v: &[f32]) -> f32 {
        v.iter().map(|x| x * x).sum::<f32>().sqrt()
    }

    #[test]
    fn the_same_text_always_embeds_to_the_same_vector() {
        let text = "The calibration bench is in aisle nine";
        let first = embed(text);
        let second = embed(text);
        assert_eq!(first.len(), DIM);
        assert_eq!(first, second, "no per-process hash seed");
        assert_eq!(first, embed(&text.to_lowercase()), "case folds");
        assert_eq!(
            first,
            embed("the  calibration, bench; is in aisle nine!"),
            "punctuation and repeated separators do not change the features"
        );
        assert!(
            (norm(&first) - 1.0).abs() < 1e-6,
            "unit length, got {}",
            norm(&first)
        );
        assert_ne!(first, embed("a completely different sentence"));
        assert_eq!(embed(""), vec![0.0f32; DIM]);
        assert_eq!(embed("   ...  "), vec![0.0f32; DIM]);
        assert_eq!(embed("").len(), DIM);
    }

    #[test]
    fn unrelated_text_scores_low_and_identical_text_scores_one() {
        let bench = embed("the calibration bench is in aisle nine");
        let lunch = embed("lunch menu for next week");
        assert_eq!(cosine(&bench, &bench), 1.0);
        let unrelated = cosine(&bench, &lunch);
        assert!(
            unrelated < 0.25,
            "unrelated texts sit at the hash-collision floor, got {unrelated}"
        );
        let related = cosine(&bench, &embed("where is the bench"));
        assert!(
            related > 0.5 && related > 2.0 * unrelated,
            "a related query scores well above an unrelated one, got {related} vs {unrelated}"
        );
        assert!(
            cosine(&bench, &embed("where is the bench")) > unrelated,
            "a related query scores above an unrelated one"
        );
        assert_eq!(cosine(&bench, &[]), 0.0, "wrong length is 0, not NaN");
        assert_eq!(cosine(&[], &[]), 0.0);
        assert_eq!(cosine(&[1.0, 0.0], &[1.0, 0.0]), 0.0, "not DIM long");
        assert_eq!(
            cosine(&vec![0.0f32; DIM], &bench),
            0.0,
            "zero norm is 0, not NaN"
        );
        assert!(cosine(&bench, &lunch).is_finite());
    }
}
