use super::*;

/// Exercise the same classification used by configuration selection against
/// the installed driver. This test reads the live ledger and PnP markers. It
/// does not prepare a driver, recover a lease, or submit a display topology.
#[test]
#[ignore = "requires an existing driver ledger with cross-profile receipts for a present device"]
fn classifies_live_duplicate_receipts_independently_of_record_order() -> anyhow::Result<()> {
    let _guard = MutationLock::acquire()?;
    let journal = crate::service_admin::windows::Paths::discover()?
        .root
        .with_file_name("EclipseVirtualDisplayCapacity")
        .join("on-demand.json");
    // load() normally initializes the private parent directory if absent.
    // A real, already-existing journal is required for this read-only probe.
    let original = std::fs::read(&journal)?;
    let state = load()?;
    let mut installed = driver::demand_instances()?;
    installed.sort();
    let mut duplicates = 0;
    let mut verified = 0;
    let mut shared = 0;
    for instance in &installed {
        let records: Vec<_> = state
            .records
            .iter()
            .filter(|record| {
                record.ready
                    && record
                        .instance
                        .as_deref()
                        .is_some_and(|id| id.eq_ignore_ascii_case(instance))
            })
            .cloned()
            .collect();
        let scopes: HashSet<_> = records.iter().map(|r| &r.scope).collect();
        if scopes.len() < 2 {
            continue;
        }
        duplicates += 1;
        let node = std::slice::from_ref(instance);
        let identity = driver::demand_identity(instance)?;
        let mut matches = 0;
        for record in &records {
            let candidate = State {
                directory: state.directory.clone(),
                records: vec![record.clone()],
            };
            let matches_markers = identity.matches(&record.token.to_string(), true);
            assert_eq!(owns_all_instances(&candidate, node)?, matches_markers);
            if matches_markers {
                matches += 1;
            } else {
                assert!(recovery_keys(record)?.is_none());
                assert!(ready_target(record).is_err());
            }
        }
        anyhow::ensure!(
            matches <= 1,
            "more than one receipt claimed the same installed device"
        );
        if matches == 1 {
            verified += 1;
        } else {
            shared += 1;
        }
        let mut combined = State {
            directory: state.directory.clone(),
            records,
        };
        assert_eq!(owns_all_instances(&combined, node)?, matches == 1);
        combined.records.reverse();
        assert_eq!(owns_all_instances(&combined, node)?, matches == 1);
    }
    anyhow::ensure!(
        verified > 0,
        "fixture needs a present protected device with both a valid receipt and a different profile's stale receipt"
    );
    let all_owned = owns_all_instances(&state, &installed)?;
    if verified == installed.len() {
        assert!(all_owned);
    }
    let mut reversed = state;
    reversed.records.reverse();
    assert_eq!(owns_all_instances(&reversed, &installed)?, all_owned);
    let mut after = driver::demand_instances()?;
    after.sort();
    anyhow::ensure!(
        after == installed,
        "installed devices changed during observation"
    );
    anyhow::ensure!(
        std::fs::read(journal)? == original,
        "ownership ledger changed during observation"
    );
    println!("installed={} duplicates={duplicates} verified={verified} shared={shared} all_owned={all_owned}", installed.len());
    Ok(())
}
