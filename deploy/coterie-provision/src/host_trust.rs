//! Does this host trust a certificate authority the server cannot afford
//! to trust?
//!
//! The Stripe client verifies api.stripe.com with rustls-webpki 0.101,
//! which has no list of the emSign intermediates whose private keys are
//! public (RUSTSEC-2026-0382) and takes its trust anchors from the host.
//! While the host trusts an emSign root, a certificate forged with one of
//! those keys verifies. Nothing here changes the host's trust store: that
//! is system-wide, and the operator's to change.

use std::path::Path;

use crate::fs_ops::FileSystem;

/// Where Debian and Ubuntu keep one file per trusted root, named after it.
const CERTS_DIR: &str = "/etc/ssl/certs";

const DISTRUSTED: &str = "emsign";

pub const UNTRUST_COMMAND: &str =
    "sudo sed -i 's|^mozilla/emSign|!mozilla/emSign|' /etc/ca-certificates.conf \
     && sudo update-ca-certificates && sudo systemctl restart coterie";

/// The warning and the command that resolves it, or `None` when the host
/// trusts no such root — or when the directory cannot be read, which
/// proves nothing either way.
pub fn distrusted_roots(fs: &dyn FileSystem) -> Option<(String, &'static str)> {
    let entries = fs.read_dir(Path::new(CERTS_DIR)).ok()?;
    let trusted = entries
        .iter()
        .filter_map(|p| p.file_name()?.to_str())
        .filter(|name| name.to_ascii_lowercase().contains(DISTRUSTED))
        .count();
    if trusted == 0 {
        return None;
    }
    Some((
        format!(
            "This server trusts {trusted} emSign root certificate(s) in {CERTS_DIR}. \
             Private keys for emSign intermediate certificates are public, and \
             Coterie's connection to Stripe cannot reject them (RUSTSEC-2026-0382): \
             until these roots are removed, anyone able to intercept this server's \
             traffic to Stripe could impersonate it."
        ),
        UNTRUST_COMMAND,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::FakeFs;

    #[test]
    fn a_host_that_trusts_an_emsign_root_is_warned_with_the_fix() {
        let fs = FakeFs::new();
        fs.put(Path::new("/etc/ssl/certs/DigiCert_Global_Root_G2.pem"), b"");
        fs.put(Path::new("/etc/ssl/certs/emSign_Root_CA_-_G1.pem"), b"");
        fs.put(Path::new("/etc/ssl/certs/emSign_ECC_Root_CA_-_C3.pem"), b"");

        let (message, command) = distrusted_roots(&fs).expect("a warning");

        assert!(message.contains("trusts 2 emSign"), "{message}");
        assert!(message.contains("RUSTSEC-2026-0382"), "{message}");
        assert!(command.contains("update-ca-certificates"), "{command}");
    }

    #[test]
    fn a_host_without_those_roots_is_told_nothing() {
        let fs = FakeFs::new();
        fs.put(Path::new("/etc/ssl/certs/DigiCert_Global_Root_G2.pem"), b"");
        assert!(distrusted_roots(&fs).is_none());
    }

    #[test]
    fn a_host_with_no_certificate_directory_is_told_nothing() {
        assert!(distrusted_roots(&FakeFs::new()).is_none());
    }
}
