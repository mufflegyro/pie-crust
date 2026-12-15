//! Fuzzy matching for the model picker.
//!
//! Case-insensitive: a direct substring beats a scattered subsequence, and a
//! match at a word boundary or the start of the text scores highest.

/// Returns a score when every character of `query` appears in `candidate` in
/// order. Higher is better; `None` means no match.
pub fn score(query: &str, candidate: &str) -> Option<i32> {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return Some(0);
    }
    let candidate = candidate.to_lowercase();
    let chars: Vec<char> = candidate.chars().collect();

    if let Some(byte_index) = candidate.find(&query) {
        let char_index = candidate[..byte_index].chars().count();
        let mut score = 1_000 - (char_index as i32).min(900);
        if char_index == 0 {
            score += 500;
        } else if is_boundary(chars[char_index - 1]) {
            score += 250;
        }
        return Some(score);
    }

    let mut score = 0;
    let mut search_from = 0;
    let mut previous = None;
    for wanted in query.chars() {
        let found = chars[search_from..]
            .iter()
            .position(|character| *character == wanted)?
            + search_from;
        score += 10;
        if let Some(previous) = previous
            && found == previous + 1
        {
            score += 15;
        }
        if found == 0 || is_boundary(chars[found - 1]) {
            score += 20;
        }
        previous = Some(found);
        search_from = found + 1;
    }
    Some(score)
}

/// Filters and orders `items` by fuzzy score. An empty query keeps the input
/// order; ties keep it too.
pub fn rank<'a, T>(query: &str, items: &'a [T], haystack: impl Fn(&T) -> String) -> Vec<&'a T> {
    let query = query.trim();
    if query.is_empty() {
        return items.iter().collect();
    }
    let mut scored: Vec<(i32, &T)> = items
        .iter()
        .filter_map(|item| score(query, &haystack(item)).map(|score| (score, item)))
        .collect();
    scored.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
    scored.into_iter().map(|(_, item)| item).collect()
}

fn is_boundary(character: char) -> bool {
    matches!(
        character,
        ' ' | '/' | '-' | '_' | ':' | '.' | '(' | '[' | '·'
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn substring_beats_subsequence() {
        let substring = score("sonnet", "Claude Sonnet 4").expect("substring match");
        let subsequence = score("sonnet", "Some Other Name Net").expect("subsequence match");
        assert!(substring > subsequence);
    }

    #[test]
    fn a_prefix_scores_highest() {
        let prefix = score("cla", "Claude Sonnet 4").expect("prefix");
        let middle = score("cla", "Deep Claude").expect("word start");
        assert!(prefix > middle);
    }

    #[test]
    fn matching_is_case_insensitive() {
        assert!(score("SONNET", "claude sonnet 4").is_some());
        assert!(score("sonnet", "CLAUDE SONNET 4").is_some());
    }

    #[test]
    fn provider_and_id_are_searchable() {
        assert!(score("openrouter", "Claude Kimi openrouter").is_some());
        assert!(score("kimi", "moonshotai/kimi-k2").is_some());
    }

    #[test]
    fn rank_orders_best_matches_first() {
        let models = [
            "Claude Haiku",
            "Some Unrelated",
            "Claude Sonnet 4",
            "OpenRouter / sonnet-tuned",
        ];
        let ranked = rank("sonnet", &models, |model| model.to_string());
        assert_eq!(ranked.len(), 2);
        assert_eq!(ranked[0], &"Claude Sonnet 4");
        assert_eq!(ranked[1], &"OpenRouter / sonnet-tuned");
    }

    #[test]
    fn an_empty_query_keeps_the_original_order() {
        let models = ["b", "a", "c"];
        let ranked = rank("", &models, |model| model.to_string());
        assert_eq!(ranked, vec![&"b", &"a", &"c"]);
    }

    #[test]
    fn no_match_returns_none() {
        assert_eq!(score("zzz", "Claude Sonnet 4"), None);
        assert_eq!(score("", "anything"), Some(0));
    }
}
