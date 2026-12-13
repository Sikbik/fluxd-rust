//! Read local kit files into a bounded buffer. Only the public projection
//! goes through RPC validation or survives while the operator reviews it.
use super::*;

fn read_private(path: &str) -> Result<Zeroizing<Vec<u8>>, String> {
    const MAX: usize = 64 * 1024;
    let path = Path::new(path);
    if !path.is_absolute() || !fs::symlink_metadata(path).is_ok_and(|m| m.is_file()) {
        return Err("Use the full path to a regular file.".into());
    }
    let file = fs::File::open(path).map_err(|_| "Cannot open the selected file.")?;
    let mut bytes = Zeroizing::new(Vec::with_capacity(MAX + 1));
    file.take((MAX + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| "Cannot read the selected file.")?;
    if bytes.is_empty() || bytes.len() > MAX {
        return Err("The selected file must be between 1 byte and 64 KiB.".into());
    }
    Ok(bytes)
}

// Borrow public fields from the wiping file buffer. Never
// deserialize arbitrary JSON strings into an owned tree of secrets.
#[derive(serde::Deserialize, serde::Serialize)]
struct Kit<'a> {
    #[serde(alias = "address")]
    vault_address: &'a str,
    network: &'a str,
    #[serde(alias = "redeemScript")]
    redeem_script_hex: &'a str,
    kind: Option<&'a str>,
    branch: Option<&'a str>,
    // Normalize the emergency kit's alternate spelling before validation.
    // A null "locktime" would shadow "unlock_locktime" in the RPC parser.
    #[serde(alias = "unlock_locktime")]
    locktime: u32,
    creation_height: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    delay_blocks: Option<u32>,
    heir_pubkey_hex: Option<&'a str>,
    heir_commit_hex: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    emergency_pubkey_hex: Option<&'a str>,
    emergency_commit_hex: Option<&'a str>,
}

impl<'a> Kit<'a> {
    fn parse(bytes: &'a [u8]) -> Result<Self, String> {
        serde_json::from_slice(bytes).map_err(|_| "Choose a vault recovery kit JSON file.".into())
    }
    fn record(
        &self,
        label: &str,
        chain_params: &ChainParams,
    ) -> Result<PqTimelockVaultRecord, String> {
        if self.vault_address.trim().is_empty() {
            return Err("The recovery kit needs a vault address.".into());
        }
        let kit = serde_json::to_value(self).map_err(|_| "Invalid recovery kit.")?;
        prepare_timelock_import(&[kit, json!(label)], chain_params)
            .map_err(|_| "Kit network, address or metadata does not match its script.".to_string())
    }
}

pub(crate) struct Import(PqTimelockVaultRecord);

impl Import {
    pub(crate) fn read(
        path: &str,
        label: &str,
        chain_params: &ChainParams,
    ) -> Result<Self, String> {
        let raw = read_private(path)?;
        Kit::parse(&raw)?.record(label, chain_params).map(Self)
    }

    pub(crate) fn details(&self) -> (&str, Kind, u32) {
        (&self.0.address, self.0.kind, self.0.locktime)
    }

    pub(crate) fn save(self, wallet: &Mutex<Wallet>) -> Result<(String, String), String> {
        let result = save_timelock_import(wallet, &self.0).map_err(|err| err.message)?;
        let status = if result["alreadyExisted"] == true {
            "This vault is already tracked. Existing keys were kept."
        } else {
            "Watching the imported vault. Keep your kit to spend."
        };
        Ok((self.0.address.clone(), status.into()))
    }
}

// Read signing material only on explicit broadcast. Kit data must be for
// this network, vault and branch. The normal signer checks each opening.
#[derive(serde::Deserialize)]
struct SigningFields<'a> {
    #[serde(alias = "heir_privkey_wif", alias = "emergency_privkey_wif")]
    wif: Option<&'a str>,
    #[serde(alias = "heir_preimage_hex", alias = "emergency_preimage_hex")]
    preimage_hex: Option<&'a str>,
}

fn read_secret(path: &str) -> Result<Zeroizing<String>, String> {
    let bytes = read_private(path)?;
    let raw = std::str::from_utf8(&bytes)
        .map_err(|_| "Expected a text file.")?
        .trim();
    if raw.is_empty() || raw.len() > 128 || !raw.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err("Provide a single WIF or hex preimage per file.".into());
    }
    Ok(Zeroizing::new(raw.to_owned()))
}

impl Overrides {
    pub(super) fn from_files(
        request: &Withdrawal,
        params: &ChainParams,
        file: &str,
        key_file: &str,
        preimage_file: &str,
    ) -> Result<Self, String> {
        use crate::pq_timelock::TimelockSpendBranch as Branch;
        let mut secrets = Self::default();
        if !file.is_empty() {
            let bytes = read_private(file)?;
            let kit = Kit::parse(&bytes)?;
            let record = kit.record("", params)?;
            let branch = if let Some(name) = kit.branch {
                Branch::parse(name).map_err(|_| "Invalid recovery kit branch.")?
            } else if record.kind == Kind::Clawback {
                Branch::Emergency
            } else {
                Branch::Heir
            };
            if record.address != request.vault_addr
                || request.branch != branch
                || !branch.matches_kind(record.kind)
            {
                return Err("Choose the recovery kit for this vault and signing branch.".into());
            }
            let fields: SigningFields<'_> =
                serde_json::from_slice(&bytes).map_err(|_| "Invalid recovery kit fields.")?;
            secrets.wif = fields.wif.map(|s| Zeroizing::new(s.to_owned()));
            secrets.preimage = fields.preimage_hex.map(|s| Zeroizing::new(s.to_owned()));
        }
        for (path, target) in [
            (key_file, &mut secrets.wif),
            (preimage_file, &mut secrets.preimage),
        ] {
            if !path.is_empty() {
                if target.is_some() {
                    return Err(
                        "The kit already supplies this field. Remove the extra file.".into(),
                    );
                }
                *target = Some(read_secret(path)?);
            }
        }
        Ok(secrets)
    }
}
