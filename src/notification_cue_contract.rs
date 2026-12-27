// Private notification cue contract.
//
// The selected recording and decoded PCM are private build inputs; neither
// the raw MP3 nor the PCM is part of this source tree or a public asset.
// The build script and the crate tests share this exact size/hash contract.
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
