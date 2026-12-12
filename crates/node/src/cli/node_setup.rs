//! Parse a single explicit key choice before sending any setup request.
use serde_json::{json, Value};

pub(super) struct Setup<'a> {
    pub txid: &'a str,
    pub vout: u32,
    pub name: &'a str,
    ip: Option<&'a str>,
    key: Option<Value>,
}

impl<'a> Setup<'a> {
    pub fn parse(args: &'a [String]) -> Result<Self, String> {
        let mut args = args.iter().map(String::as_str);
        let mut positional = Vec::new();
        let mut ip = None;
        let mut key = None;
        while let Some(flag) = args.next() {
            match flag {
                "--ip" if ip.is_some() => return Err("Specify --ip only once".into()),
                "--ip" => {
                    ip = Some(
                        args.next()
                            .filter(|s| !s.starts_with("--"))
                            .ok_or("Missing value for --ip")?,
                    )
                }
                "--key" | "--clear-key" | "--generate-key" | "--use-ssp-key" if key.is_some() => {
                    return Err("Choose only one FluxNode operator key option".into());
                }
                "--generate-key" => key = Some(json!({"source":"generate"})),
                "--use-ssp-key" => key = Some(json!({"source":"ssp-bip48"})),
                "--clear-key" => key = Some(Value::Null),
                "--key" => {
                    eprintln!("The --key value can appear in process lists and shell history. Use TUI Setup to import a key or --generate-key for a new node.");
                    let wif = args
                        .next()
                        .filter(|s| !s.starts_with("--"))
                        .ok_or("Missing value for --key")?;
                    if wif.trim().is_empty() {
                        return Err(
                            "Empty operator key. Use --clear-key to remove a saved key.".into()
                        );
                    }
                    key = Some(Value::String(wif.into()));
                }
                other if other.starts_with("--") => return Err("Unknown node setup option".into()),
                other => positional.push(other),
            }
        }
        let [txid, vout, name] = positional.as_slice() else {
            return Err("usage: fluxd-rust nodes setup <txid> <vout> <name> [--ip <ip>] [--generate-key | --use-ssp-key | --key <wif> | --clear-key]".into());
        };
        let vout = vout
            .parse()
            .map_err(|_| "Invalid collateral output index")?;
        Ok(Self {
            txid,
            vout,
            name,
            ip,
            key,
        })
    }

    pub fn into_params(self) -> Value {
        let mut params = vec![
            json!(self.txid),
            json!(self.vout),
            json!(self.name),
            json!(self.ip),
        ];
        // Omitting this argument keeps the existing key. Null explicitly clears it.
        params.extend(self.key);
        Value::Array(params)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup(extra: &[&str]) -> Result<Value, String> {
        let args = ["txid", "3", "node"]
            .into_iter()
            .chain(extra.iter().copied())
            .map(str::to_owned)
            .collect::<Vec<_>>();
        Setup::parse(&args).map(Setup::into_params)
    }

    #[test]
    fn node_setup_distinguishes_keep_clear_and_each_operator_choice() {
        assert_eq!(setup(&[]).unwrap(), json!(["txid", 3, "node", null]));
        assert_eq!(
            setup(&["--clear-key"]).unwrap(),
            json!(["txid", 3, "node", null, null])
        );
        assert_eq!(
            setup(&["--generate-key", "--ip", "127.0.0.1"]).unwrap(),
            json!(["txid",3,"node","127.0.0.1",{"source":"generate"}])
        );
        assert_eq!(
            setup(&["--use-ssp-key"]).unwrap()[4],
            json!({"source":"ssp-bip48"})
        );
        assert_eq!(setup(&["--key", "placeholder"]).unwrap()[4], "placeholder");
    }

    #[test]
    fn node_setup_rejects_blank_missing_or_conflicting_choices() {
        for bad in [
            &["--key", ""][..],
            &["--key", " "],
            &["--key"],
            &["--key", "--clear-key"],
            &["--clear-key", "--clear-key"],
            &["--generate-key", "--use-ssp-key"],
            &["--key", "placeholder", "--generate-key"],
            &["--ip", "--use-ssp-key"],
            &["--generate-key", "--clear-key"],
            &["--unknown"],
        ] {
            assert!(setup(bad).is_err());
        }
    }
}
