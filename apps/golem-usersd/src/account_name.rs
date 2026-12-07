const LONGEST_NAME: usize = 32;

pub(crate) fn validate_account_name(name: &str) -> Result<(), String> {
    let mut characters = name.chars();
    let starts_well = characters
        .next()
        .is_some_and(|first| first.is_ascii_lowercase() || first == '_');
    let continues_well =
        characters.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-');
    if starts_well && continues_well && name.len() <= LONGEST_NAME {
        Ok(())
    } else {
        Err(format!(
            "{name:?} is not a valid account name: use a lowercase letter or _ first, then lowercase letters, digits, _ or -, at most {LONGEST_NAME} characters"
        ))
    }
}
