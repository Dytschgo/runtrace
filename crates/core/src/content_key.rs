use anyhow::{Result, anyhow};
use rand::RngCore;

pub fn key(create: bool) -> Result<[u8; 32]> {
    let entry = keyring::Entry::new("t3-usage-intelligence", "content-key-v1")?;
    match entry.get_password() {
        Ok(x) => Ok(hex::decode(x)?
            .try_into()
            .map_err(|_| anyhow!("Invalid keychain key length"))?),
        Err(keyring::Error::NoEntry) if create => {
            let mut k = [0u8; 32];
            rand::thread_rng().fill_bytes(&mut k);
            entry.set_password(&hex::encode(k))?;
            Ok(k)
        }
        Err(_) => Err(anyhow!(
            "OS keychain unavailable; run t3ui init or use redacted_only"
        )),
    }
}
