//! Bounded `skills.index_desc_limit` formatting and cache invalidation (`V1-2`).

/// Default maximum characters retained per skill description in the index.
pub const DEFAULT_INDEX_DESC_LIMIT: usize = 60;
/// Lower bound for `skills.index_desc_limit`.
pub const MIN_INDEX_DESC_LIMIT: usize = 60;
/// Upper bound for `skills.index_desc_limit`.
pub const MAX_INDEX_DESC_LIMIT: usize = 1024;

/// Clamps `skills.index_desc_limit` to `[MIN_INDEX_DESC_LIMIT, MAX_INDEX_DESC_LIMIT]`.
#[must_use]
pub const fn clamp_index_desc_limit(raw: usize) -> usize {
    if raw < MIN_INDEX_DESC_LIMIT {
        MIN_INDEX_DESC_LIMIT
    } else if raw > MAX_INDEX_DESC_LIMIT {
        MAX_INDEX_DESC_LIMIT
    } else {
        raw
    }
}

/// Resolves `skills.index_desc_limit` from optional config, clamping to `[60, 1024]`.
#[must_use]
pub const fn effective_index_desc_limit(configured: Option<usize>) -> usize {
    match configured {
        Some(raw) => clamp_index_desc_limit(raw),
        None => DEFAULT_INDEX_DESC_LIMIT,
    }
}

/// Normalizes whitespace and clips `description` to at most `clamp_index_desc_limit(limit)`
/// Unicode scalar values, retaining the last complete word before a line break or budget limit
/// and appending `"..."` when truncated. Falls back to safe scalar-boundary slicing only when
/// no complete word fits within the budget.
#[must_use]
pub fn truncate_skill_description(description: &str, limit: usize) -> String {
    let max_chars = clamp_index_desc_limit(limit);
    let normalized: String = description.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut indices = normalized.char_indices();
    let keep = max_chars - 3;
    let Some((keep_end, _)) = indices.nth(keep) else {
        return normalized;
    };
    let Some((head_end, _)) = indices.next() else {
        return normalized;
    };
    if indices.nth(1).is_none() {
        return normalized;
    }
    let head = &normalized[..head_end];
    let clipped = head
        .rfind(' ')
        .map(|idx| trim_clipped_tail(&head[..idx]))
        .filter(|prefix| !prefix.is_empty())
        .unwrap_or(&normalized[..keep_end]);
    format!("{clipped}...")
}

fn trim_clipped_tail(prefix: &str) -> &str {
    prefix.trim_end_matches([
        ' ', '.', ',', ';', ':', '-', '\u{2013}', '\u{2014}', '(', '/',
    ])
}

/// Cache key binding a rendered skills index to both its source fingerprint and `desc_limit`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SkillIndexCacheKey {
    pub desc_limit: usize,
    pub source_fingerprint: String,
}

/// In-memory skills index cache that automatically invalidates whenever
/// `skills.index_desc_limit` or the source fingerprint changes.
#[derive(Debug, Default)]
pub struct SkillIndexCache {
    cached: Option<(SkillIndexCacheKey, Vec<(String, String)>)>,
    builds: usize,
}

impl SkillIndexCache {
    /// Number of times the index has been built (for verifying cache reuse).
    #[must_use]
    pub const fn build_count(&self) -> usize {
        self.builds
    }

    /// Returns cached `(name, truncated_description)` entries if both `source_fingerprint`
    /// and the clamped `desc_limit` match; otherwise rebuilds and caches the index.
    pub fn get_or_build(
        &mut self,
        source_fingerprint: &str,
        raw_desc_limit: usize,
        entries: &[(&str, &str)],
    ) -> &[(String, String)] {
        let key = SkillIndexCacheKey {
            desc_limit: clamp_index_desc_limit(raw_desc_limit),
            source_fingerprint: source_fingerprint.to_string(),
        };
        let hit = self.cached.as_ref().is_some_and(|(k, _)| *k == key);
        if !hit {
            let built: Vec<(String, String)> = entries
                .iter()
                .map(|(name, desc)| {
                    (
                        (*name).to_string(),
                        truncate_skill_description(desc, key.desc_limit),
                    )
                })
                .collect();
            self.builds += 1;
            self.cached = Some((key, built));
        }
        &self.cached.as_ref().expect("populated").1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamps_limit_truncates_utf8_and_invalidates_cache_on_limit_or_source_change() {
        assert_eq!(effective_index_desc_limit(None), 60);
        assert_eq!(effective_index_desc_limit(Some(0)), 60);
        assert_eq!(effective_index_desc_limit(Some(60)), 60);
        assert_eq!(effective_index_desc_limit(Some(200)), 200);
        assert_eq!(effective_index_desc_limit(Some(1024)), 1024);
        assert_eq!(effective_index_desc_limit(Some(9999)), 1024);

        let short = truncate_skill_description("  hello\n  world  ", 60);
        assert_eq!(short, "hello world");

        // Exact boundaries at 60 and 1024 chars are not truncated; +1 char truncates with "...".
        let exact_60 = "α".repeat(60);
        assert_eq!(truncate_skill_description(&exact_60, 60), exact_60);
        let over_60 = "α".repeat(61);
        let t60 = truncate_skill_description(&over_60, 60);
        assert_eq!(t60.chars().count(), 60);
        assert!(t60.ends_with("..."));

        let exact_1024 = "b".repeat(1024);
        assert_eq!(truncate_skill_description(&exact_1024, 1024), exact_1024);
        let over_1024 = "b".repeat(1025);
        let t1024 = truncate_skill_description(&over_1024, 2000);
        assert_eq!(t1024.chars().count(), 1024);
        assert!(t1024.ends_with("..."));

        let mut cache = SkillIndexCache::default();
        let src = [("alpha", over_60.as_str())];
        let first = cache.get_or_build("fp-1", 60, &src).to_vec();
        assert_eq!(cache.build_count(), 1);
        assert_eq!(first[0].1.chars().count(), 60);

        // Cache hit with identical fingerprint and equivalent clamped limit does NOT rebuild.
        assert_eq!(cache.get_or_build("fp-1", 10, &src), first.as_slice());
        assert_eq!(cache.build_count(), 1);

        // Changing index_desc_limit invalidates cached entry immediately.
        let wider_len = cache.get_or_build("fp-1", 80, &src)[0].1.chars().count();
        assert_eq!(wider_len, 61);
        assert_eq!(cache.build_count(), 2);

        // Changing source fingerprint invalidates cached entry immediately.
        let _ = cache.get_or_build("fp-2", 80, &src);
        assert_eq!(cache.build_count(), 3);
    }

    #[test]
    fn keeps_last_complete_word_before_line_break_or_whitespace_boundary() {
        let prefix = "Use when reviewing deployment records for staging release";
        assert_eq!(prefix.chars().count(), 57);
        for sep in [" ", "\n", "\r\n", "\t", "\u{00a0}"] {
            let desc = format!("{prefix}{sep}notes");
            let clipped = truncate_skill_description(&desc, 60);
            assert_eq!(clipped, format!("{prefix}..."), "sep={sep:?}");
            assert_eq!(clipped.chars().count(), 60);
        }

        // Exact lengths 57, 58, 59, and 60 fit within the 60-char budget without truncation.
        for len in 57..=60 {
            let exact = "a".repeat(len);
            assert_eq!(truncate_skill_description(&exact, 60), exact, "len={len}");
        }

        // Mid-word cut falls back to the preceding complete word.
        let mid_word = format!("{prefix}s notes");
        assert_eq!(
            truncate_skill_description(&mid_word, 60),
            "Use when reviewing deployment records for staging..."
        );
    }

    #[test]
    fn trims_trailing_delimiters_and_falls_back_on_oversized_tokens() {
        let tail = "x".repeat(60);
        for delim in [
            ".", ",", ";", ":", "-", "\u{2013}", "\u{2014}", "(", "/", " ,",
        ] {
            let desc = format!("alpha bravo{delim} {tail}");
            assert_eq!(
                truncate_skill_description(&desc, 60),
                "alpha bravo...",
                "delim={delim:?}"
            );
        }

        // Single contiguous word of 57 chars followed by another word stays intact.
        let exact_word = format!("{} tail", "é".repeat(57));
        assert_eq!(
            truncate_skill_description(&exact_word, 60),
            format!("{}...", "é".repeat(57))
        );

        // Single contiguous token of 58+ chars falls back to char-boundary slicing.
        let oversized = format!("{} tail", "é".repeat(58));
        assert_eq!(
            truncate_skill_description(&oversized, 60),
            format!("{}...", "é".repeat(57))
        );

        // Punctuation-only prefix before first space falls back instead of emitting bare "...".
        let punct_only = format!("((( {tail}");
        let fallback = truncate_skill_description(&punct_only, 60);
        assert_eq!(fallback.chars().count(), 60);
        assert!(fallback.starts_with("((( xxx"));
        assert!(fallback.ends_with("..."));
    }
}
