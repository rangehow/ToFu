//! CJK-bigram + Latin tokenizer.
//!
//! Byte-for-byte the token list of `lib/memory/relevance/_tokenize.py`:
//! lowercase first, split the Latin stream on every character outside
//! `[a-z0-9_]` (after replacing `-`/`_` with spaces), drop stop words and
//! one-character tokens, then append overlapping bigrams for contiguous CJK
//! runs. Latin tokens come first, CJK bigrams last, both in source order.

/// Same set as `_STOP_WORDS` in the Python owner, kept sorted for lookup.
const STOP_WORDS: &[&str] = &[
    "a", "all", "an", "and", "any", "are", "as", "at", "be", "but", "by", "can", "do", "for",
    "from", "get", "had", "has", "have", "he", "her", "his", "how", "if", "in", "is", "it", "its",
    "may", "new", "no", "not", "of", "on", "one", "or", "our", "out", "set", "she", "so", "that",
    "the", "they", "this", "to", "too", "two", "use", "was", "we", "what", "when", "who", "will",
    "with", "you",
];

fn is_stop_word(token: &str) -> bool {
    STOP_WORDS.binary_search(&token).is_ok()
}

fn is_cjk(character: char) -> bool {
    matches!(
        character as u32,
        0x3040..=0x30ff | 0x3400..=0x4dbf | 0x4e00..=0x9fff | 0xf900..=0xfaff
    )
}

fn flush_cjk_run(run: &mut Vec<char>, tokens: &mut Vec<String>) {
    match run.len() {
        0 => {}
        1 => tokens.push(run[0].to_string()),
        _ => {
            for pair in run.windows(2) {
                tokens.push(pair.iter().collect());
            }
        }
    }
    run.clear();
}

/// `_cjk_tokens`: overlapping bigrams, unigram for an isolated CJK character.
pub fn cjk_tokens(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut run = Vec::new();
    for character in text.chars() {
        if is_cjk(character) {
            run.push(character);
        } else {
            flush_cjk_run(&mut run, &mut tokens);
        }
    }
    flush_cjk_run(&mut run, &mut tokens);
    tokens
}

fn is_latin_token_character(character: char) -> bool {
    character.is_ascii_lowercase() || character.is_ascii_digit() || character == '_'
}

/// `_tokenize`: lowercase Latin stream plus CJK bigrams.
pub fn tokenize(text: &str) -> Vec<String> {
    let lowered: String = text.chars().flat_map(char::to_lowercase).collect();
    let mut tokens = Vec::new();
    let mut current = String::new();
    for character in lowered.chars() {
        if character == '-' || character == '_' {
            if !current.is_empty() {
                push_latin_token(&mut current, &mut tokens);
            }
            continue;
        }
        if is_latin_token_character(character) {
            current.push(character);
        } else if !current.is_empty() {
            push_latin_token(&mut current, &mut tokens);
        }
    }
    if !current.is_empty() {
        push_latin_token(&mut current, &mut tokens);
    }
    tokens.extend(cjk_tokens(&lowered));
    tokens
}

fn push_latin_token(current: &mut String, tokens: &mut Vec<String>) {
    if current.len() > 1 && !is_stop_word(current) {
        tokens.push(std::mem::take(current));
    } else {
        current.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latin_subtokens_match_the_oracle_examples() {
        assert_eq!(
            tokenize("flask_migration-test"),
            vec!["flask", "migration", "test"]
        );
        assert_eq!(tokenize("Hello, THE world!"), vec!["hello", "world"]);
    }

    #[test]
    fn cjk_bigrams_and_unigrams() {
        assert_eq!(cjk_tokens("中文海报"), vec!["中文", "文海", "海报"]);
        assert_eq!(cjk_tokens("好"), vec!["好"]);
        assert_eq!(cjk_tokens("hello 123"), Vec::<String>::new());
        assert_eq!(cjk_tokens("こんにち"), vec!["こん", "んに", "にち"]);
    }

    #[test]
    fn mixed_streams_keep_latin_before_cjk() {
        let tokens = tokenize("生成海报 generate_image NO-TEXT");
        assert!(tokens.contains(&"generate".to_string()));
        assert!(tokens.contains(&"image".to_string()));
        assert!(tokens.contains(&"text".to_string()));
        assert!(tokens.contains(&"生成".to_string()));
        assert!(tokens.contains(&"海报".to_string()));
        let first_cjk = tokens.iter().position(|token| token == "生成").unwrap();
        let last_latin = tokens.iter().rposition(|token| token == "text").unwrap();
        assert!(last_latin < first_cjk);
    }
}
