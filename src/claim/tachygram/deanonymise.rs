use crate::{
    claim::tachygram::{Signature, Tachygram},
    resource::id::{IDSeed, PrivateKey},
};

#[derive(Debug, Clone, PartialEq, Copy)]
pub struct Ciphertext(pub u128);

#[derive(Debug, Clone, Copy)]
pub struct ExtractionProof;

impl Signature {
    /// Extract private key given signature on duplicate nonce
    pub fn extract_privkey(&self, duplicate: &Self) -> PrivateKey {
        PrivateKey(self.0 ^ duplicate.0)
    }
}

impl Tachygram {
    pub fn deanonymise(&self, duplicate: &Self) -> (IDSeed, ExtractionProof) {
        // The same ephemeral pubkey has been used twice.
        assert_eq!(self.pubkey, duplicate.pubkey);

        // Extract the ephemeral privkey
        let privkey = self.sig.extract_privkey(&duplicate.sig);

        // Decrypt the ciphtertext using the extracted privkey
        let id = IDSeed(self.enc_id.0 ^ privkey.0);

        (id, ExtractionProof)
    }
}
