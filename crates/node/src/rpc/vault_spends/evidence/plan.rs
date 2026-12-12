use super::*;

// Only script digests and offsets survive a call. They affect the order in
// which we look for evidence, never whether a spend is considered proved.
type Cursors = HashMap<(Hash256, bool), usize>;
static CURSORS: OnceLock<Mutex<Cursors>> = OnceLock::new();

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Priority {
    Anchor,
    Index,
    Attempt,
    Recent,
}

struct Heights {
    tip: i32,
    selected: HashMap<i32, Priority>,
}

impl Heights {
    fn add(&mut self, height: i32, priority: Priority) -> bool {
        if height <= 0 || height > self.tip {
            return true;
        }
        if let Some(existing) = self.selected.get_mut(&height) {
            *existing = priority.min(*existing);
        } else if self.selected.len() == MAX_HEIGHTS {
            return false;
        } else {
            self.selected.insert(height, priority);
        }
        true
    }

    fn ordered(self) -> Vec<i32> {
        let mut entries: Vec<_> = self.selected.into_iter().collect();
        entries.sort_unstable_by_key(|&(h, priority)| {
            let newest_first = matches!(priority, Priority::Index | Priority::Recent);
            (priority, if newest_first { -h } else { h })
        });
        entries.into_iter().map(|(height, _)| height).collect()
    }
}

pub(super) struct Plan {
    pub(super) heights: Vec<i32>,
    pub(super) limited: bool,
    pub(super) empty_cache_key: Option<Hash256>,
}

pub(super) fn heights<S: KeyValueStore>(
    chain: &ChainState<S>,
    tip: i32,
    targets: &HashMap<Vec<u8>, Target>,
    alarms: bool,
) -> Result<Plan, String> {
    let mut ordered: Vec<_> = targets.values().collect();
    ordered.sort_unstable_by(|a, b| a.script.cmp(&b.script));
    let digest = sha256(
        &ordered
            .iter()
            .map(|t| t.script.as_slice())
            .collect::<Vec<_>>()
            .concat(),
    );
    let key = (digest, alarms);
    let cursors = CURSORS.get_or_init(Mutex::default);
    let start = cursors
        .lock()
        .map_err(|_| "vault scan lock poisoned")?
        .get(&key)
        .copied()
        .unwrap_or(0)
        % ordered.len().max(1);
    ordered.rotate_left(start);
    let mut wanted = Heights {
        tip,
        selected: HashMap::new(),
    };
    let discover = ordered.iter().any(|t| {
        t.anchor.is_none()
            && t.attempt_height
                .is_none_or(|h| i64::from(h) <= i64::from(tip))
    });
    // Reserve space before looking up older index hints. In particular,
    // the most recent 500 alarm heights must fit even on a busy address.
    let lookback = if alarms {
        ALARM_LOOKBACK
    } else if discover {
        RECENT
    } else {
        0
    };
    for h in (1..=tip).rev().take(lookback as usize) {
        wanted.add(h, Priority::Recent);
    }

    let address_ready = chain.index_ready(SecondaryIndex::Address);
    let spent_ready = chain.index_ready(SecondaryIndex::Spent);
    let tx_ready = chain.index_ready(SecondaryIndex::Tx);
    let mut searches = 0;
    let mut deltas = 0;
    let mut processed = 0;
    for t in &ordered {
        if let Some((h, _)) = t.anchor {
            // A restoring node may not have reached the anchor yet.
            if let Ok(h) = i32::try_from(h) {
                if !wanted.add(h, Priority::Anchor) {
                    break;
                }
            }
        } else if t
            .attempt_height
            .is_none_or(|h| i64::from(h) <= i64::from(tip))
        {
            if let Some(h) = t.attempt_height.map(|h| h as i32) {
                let end = tip.min(h.saturating_add(ATTEMPT_WINDOW));
                if h < end && !(h + 1..=end).all(|height| wanted.add(height, Priority::Attempt)) {
                    break;
                }
            }
            if searches == MAX_HEIGHTS {
                break;
            }
            searches += 1;
            let spent = if let Some(op) = t.inputs.keys().next().filter(|_| spent_ready) {
                chain
                    .spent_info(op)
                    .map_err(|e| e.to_string())?
                    .and_then(|info| i32::try_from(info.block_height).ok())
            } else {
                None
            };
            if let Some(h) = spent.or_else(|| {
                t.txid
                    .filter(|_| tx_ready)
                    .and_then(|id| indexed_height(chain, &id))
            }) {
                if !wanted.add(h, Priority::Index) {
                    break;
                }
            } else if address_ready {
                let mut limited = false;
                let result = chain.for_each_address_delta(&t.script, &mut |d| {
                    deltas += 1;
                    if d.spending && (alarms || !t.inputs.is_empty() || t.txid == Some(d.txid)) {
                        if let Ok(h) = i32::try_from(d.height) {
                            limited = !wanted.add(h, Priority::Index);
                        }
                    }
                    if deltas == MAX_DELTAS || limited {
                        limited = true;
                        return Err(StoreError::Backend("vault history limit reached".into()));
                    }
                    Ok(())
                });
                if limited {
                    break;
                }
                result.map_err(|e| e.to_string())?;
            }
        }
        processed += 1;
    }
    let limited = processed < ordered.len();
    if limited {
        // Retry the partial target first next time. A single script that
        // exceeds the index budget by itself must not starve its neighbours.
        let next = (start + processed.max(1)) % ordered.len();
        let mut offsets = cursors.lock().map_err(|_| "vault scan lock poisoned")?;
        if offsets.len() >= 16 && !offsets.contains_key(&key) {
            offsets.clear();
        }
        offsets.insert(key, next);
    }
    Ok(Plan {
        heights: wanted.ordered(),
        limited,
        empty_cache_key: (alarms || discover).then_some(digest),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpc::vault_spends::tests::Fixture;
    use fluxd_chainstate::state::ChainStateOptions;

    fn tracked(n: u32, anchor: bool) -> (Vec<u8>, Target) {
        let mut script = n.to_le_bytes().to_vec();
        script.push(u8::from(anchor));
        (
            script.clone(),
            Target {
                address: format!("tracked-{n}"),
                script,
                redeem: Vec::new(),
                kind: None,
                inputs: HashMap::new(),
                txid: None,
                anchor: anchor.then_some((n, [0; 32])),
                attempt_height: (!anchor).then_some(n * 100),
            },
        )
    }

    #[test]
    fn every_anchor_gets_a_turn_past_the_shared_limit() {
        let f = Fixture::new(ChainStateOptions::standard());
        let count = MAX_HEIGHTS as u32 + 17;
        let targets = (1..=count)
            .map(|n| tracked(n, true))
            .collect::<HashMap<_, _>>();
        let mut found = HashSet::new();
        for _ in 0..2 {
            let plan = heights(&f.chain, count as i32, &targets, false).unwrap();
            assert!(plan.limited);
            assert_eq!(plan.heights.len(), MAX_HEIGHTS);
            assert_eq!(plan.empty_cache_key, None);
            found.extend(plan.heights);
        }
        assert_eq!(found, (1..=count as i32).collect());
    }

    #[test]
    fn rotating_attempt_windows_always_reserve_recent_coverage() {
        let f = Fixture::new(ChainStateOptions::standard());
        let targets = (1..=200)
            .map(|n| tracked(n, false))
            .collect::<HashMap<_, _>>();
        let tip = 25_000;
        let mut found = HashSet::new();
        for _ in 0..3 {
            let plan = heights(&f.chain, tip, &targets, false).unwrap();
            let page = plan.heights.into_iter().collect::<HashSet<_>>();
            assert!(plan.limited);
            assert_eq!(page.len(), MAX_HEIGHTS);
            assert!((tip - RECENT + 1..=tip).all(|h| page.contains(&h)));
            found.extend(page);
        }
        for n in 1..=200 {
            assert!((n * 100 + 1..=n * 100 + ATTEMPT_WINDOW).all(|h| found.contains(&h)));
        }
        let alarm = heights(&f.chain, tip, &targets, true).unwrap();
        assert!(alarm.limited);
        assert!((tip - ALARM_LOOKBACK + 1..=tip).all(|h| alarm.heights.contains(&h)));
    }
}
