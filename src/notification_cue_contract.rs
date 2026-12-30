// The build script and crate tests share the bundled notification cue contract.
use sha2::{Digest, Sha256};

pub(crate) const SIZE: usize = 373_248;
pub(crate) const SHA256: &str = "d278414fa3f30efeba3f08d334859c565d2acfd7bb306379bfe33131adf7dd5f";

pub(crate) fn matches(bytes: &[u8]) -> bool {
    bytes.len() == SIZE && format!("{:x}", Sha256::digest(bytes)) == SHA256
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notification_cue_contract_rejects_wrong_size_and_hash() {
        assert!(!matches(&[]));
        assert!(!matches(&vec![0u8; SIZE.saturating_sub(1)]));
        assert!(!matches(&vec![0u8; SIZE]));
    }
}
