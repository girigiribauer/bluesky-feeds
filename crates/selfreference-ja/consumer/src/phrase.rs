const NAMES: [&str; 2] = ["おじさん", "おばさん"];
const MIN_PHRASE_CHARS: usize = 3;
const MAX_TRAILING_CHARS: usize = 40;

pub fn is_self_reference(text: &str) -> bool {
    NAMES.iter().any(|name| {
        text.match_indices(name).any(|(at, _)| {
            let before = &text[..at];
            let after = &text[at + name.len()..];
            starts_with_separator(after) && repeats_phrase(before, after, name)
        })
    })
}

fn starts_with_separator(text: &str) -> bool {
    text.chars().next().is_some_and(|c| !c.is_alphanumeric())
}

fn repeats_phrase(before: &str, after: &str, name: &str) -> bool {
    let phrase = words_only(before);
    let after = words_only(after);

    if phrase.len() < MIN_PHRASE_CHARS || !after.starts_with(&phrase) {
        return false;
    }

    let trailing: String = after[phrase.len()..].iter().collect();
    let phrase: String = phrase.iter().collect();
    !phrase.replace(name, "").is_empty()
        && !NAMES.iter().any(|name| trailing.starts_with(name))
        && trailing.chars().count() <= MAX_TRAILING_CHARS
}

fn words_only(text: &str) -> Vec<char> {
    text.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// おじさんの前後で同じ言葉を繰り返す投稿を拾うこと
    #[test]
    fn test_accepts_repeated_phrase() {
        assert!(is_self_reference(
            "傘は玄関に置けよおじさん「傘は玄関に置けよ」"
        ));
    }

    /// おばさんでも同じように拾うこと
    #[test]
    fn test_accepts_obasan() {
        assert!(is_self_reference("窓を拭けおばさん「窓を拭け」"));
    }

    /// 前後の言葉が違う投稿は拾わないこと
    #[test]
    fn test_rejects_different_phrase() {
        assert!(!is_self_reference("隣のおじさん「おはよう」"));
    }

    /// 区切りは、カッコでなく空白や改行や感嘆符でもよいこと
    #[test]
    fn test_accepts_any_separator() {
        assert!(is_self_reference("靴下を畳めおじさん 靴下を畳め"));
        assert!(is_self_reference(
            "消しゴムは丸いぞおじさん\n消しゴムは丸いぞ"
        ));
        assert!(is_self_reference("靴下を畳めおじさん！靴下を畳め"));
    }

    /// 2回目の言葉のすぐ後にまた名乗っている投稿は拾わないこと
    #[test]
    fn test_rejects_naming_again() {
        assert!(!is_self_reference(
            "みんな靴下を畳めおばさん！みんな靴下を畳めおばさんだよ！"
        ));
        assert!(!is_self_reference("となりのおばさん…となりのおばさん…"));
    }

    /// おじさんの直後に区切りがない普通の文章は拾わないこと
    #[test]
    fn test_rejects_plain_sentence_without_separator() {
        assert!(!is_self_reference(
            "となりのおじさんととなりの犬が並んで歩いていた"
        ));
    }

    /// 言葉の中の記号や大文字小文字の違いは無視して比べること
    #[test]
    fn test_ignores_symbols_and_case() {
        assert!(is_self_reference(
            "『ABC』は三文字だぞおじさん「Abc は三文字だぞ！！」"
        ));
    }

    /// 繰り返す言葉より前に別の文章がある投稿は拾わないこと
    #[test]
    fn test_rejects_leading_text() {
        assert!(!is_self_reference(
            "今日は晴れています\n窓を拭けおばさん「窓を拭け」"
        ));
    }

    /// 名乗りの終わりとセリフの始まりだけが同じ投稿は拾わないこと
    #[test]
    fn test_rejects_partial_overlap() {
        assert!(!is_self_reference(
            "駅へ向かうおばさん\n「向かうのは来週なんだけどね」"
        ));
    }

    /// 繰り返す言葉は3文字から拾い、2文字では拾わないこと
    #[test]
    fn test_phrase_needs_three_chars() {
        assert!(is_self_reference("畳めよおじさん「畳めよ」"));
        assert!(!is_self_reference("畳めおじさん「畳め」"));
    }

    /// おじさんと呼び続けているだけの投稿は拾わないこと
    #[test]
    fn test_rejects_repeating_only_the_name() {
        assert!(!is_self_reference("おじさん！おじさん！おじさん！"));
    }

    /// 後ろに続く文章は40文字まで拾い、41文字からは拾わないこと
    #[test]
    fn test_trailing_text_is_limited_to_40_chars() {
        let post = |n: usize| format!("靴下を畳めおじさん「靴下を畳め」\n{}", "あ".repeat(n));

        assert!(is_self_reference(&post(40)));
        assert!(!is_self_reference(&post(41)));
    }

    /// 後ろの文字数に、記号や空白は数えないこと
    #[test]
    fn test_trailing_symbols_are_not_counted() {
        let post = format!("靴下を畳めおじさん「靴下を畳め{}」", "！".repeat(100));

        assert!(is_self_reference(&post));
    }
}
