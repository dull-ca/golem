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

    #[test]
    fn only_lowercase_names_of_at_most_32_characters_are_account_names() {
        for good in [
            "inwardtravel",
            "_apt",
            "www-data",
            "a1_b-2",
            &"a".repeat(32),
        ] {
            assert_eq!(validate_account_name(good), Ok(()), "{good:?}");
        }
        for bad in [
            "",
            "Upper",
            "1abc",
            "-dash",
            "a/b",
            "../../x",
            "a\"\nb",
            &"a".repeat(33),
        ] {
            assert_eq!(
                validate_account_name(bad),
                Err(InvalidAccountName),
                "{bad:?}"
            );
        }
    }
}
