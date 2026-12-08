pub(crate) fn validate_account_name(name: &str) -> Result<(), String> {
    usersd_wire::validate_account_name(name)
        .map_err(|rule| format!("{name:?} is not a valid account name: {rule}"))
}
