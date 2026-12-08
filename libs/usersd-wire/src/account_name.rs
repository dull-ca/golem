pub const LONGEST_ACCOUNT_NAME: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error(
    "use a lowercase letter or _ first, then lowercase letters, digits, _ or -, at most {LONGEST_ACCOUNT_NAME} characters"
)]
pub struct InvalidAccountName;

pub fn validate_account_name(name: &str) -> Result<(), InvalidAccountName> {
    let mut characters = name.chars();
    let starts_well = characters
        .next()
        .is_some_and(|first| first.is_ascii_lowercase() || first == '_');
    let continues_well =
        characters.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-');
    if starts_well && continues_well && name.len() <= LONGEST_ACCOUNT_NAME {
        Ok(())
    } else {
        Err(InvalidAccountName)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const ACCOUNT_NAME: &str = "[a-z_][a-z0-9_-]{0,31}";

    fn with_a_foreign_character() -> impl Strategy<Value = String> {
        (ACCOUNT_NAME, any::<prop::sample::Index>(), "[^a-z0-9_-]").prop_map(
            |(name, position, foreign)| {
                let mut characters: Vec<char> = name.chars().collect();
                let at = position.index(characters.len() + 1);
                characters.splice(at..at, foreign.chars());
                characters.into_iter().collect()
            },
        )
    }

    fn not_an_account_name() -> impl Strategy<Value = String> {
        prop_oneof![
            Just(String::new()),
            "[^a-z_][a-z0-9_-]{0,31}",
            "[a-z_][a-z0-9_-]{32,40}",
            with_a_foreign_character(),
        ]
    }

    #[test]
    fn a_path_or_a_quote_and_newline_in_a_name_is_not_an_account_name() {
        for hostile in ["../../x", "a/b", "a\"\nb"] {
            assert_eq!(
                validate_account_name(hostile),
                Err(InvalidAccountName),
                "{hostile:?}"
            );
        }
    }

    proptest! {
        #[test]
        fn a_lowercase_name_of_at_most_32_characters_is_an_account_name(name in ACCOUNT_NAME) {
            prop_assert_eq!(validate_account_name(&name), Ok(()));
        }

        #[test]
        fn an_empty_long_or_foreign_name_is_not_an_account_name(name in not_an_account_name()) {
            prop_assert_eq!(validate_account_name(&name), Err(InvalidAccountName));
        }
    }
}
