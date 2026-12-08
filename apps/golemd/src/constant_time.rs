/// Compare in time that depends on the token's length but not its bytes: the
/// fold reads every byte whatever the first mismatch is, so a caller cannot
/// learn the secret one character at a time from response timing. Written by
/// hand rather than pulled from a crate — it is five lines, and golem takes no
/// dependency for it.
///
/// NOTE: the length guard leaks the secret's length before any comparison
/// runs. That is accepted (ADR 0042): the token is 32 random bytes from the
/// harness's `secrets.token_urlsafe`, and knowing how long it is buys an
/// attacker nothing they could not already assume.
pub(crate) fn token_matches(presented: &str, required: &str) -> bool {
    let (p, r) = (presented.as_bytes(), required.as_bytes());
    if p.len() != r.len() {
        return false;
    }
    p.iter().zip(r).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0
}
