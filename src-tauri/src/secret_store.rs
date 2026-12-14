use std::collections::{HashMap, HashSet};

pub(crate) const SAVED_KEY_MASK: &str = "••••••••";

pub(crate) trait SecretStore {
    fn saved_providers(&self) -> Result<HashSet<String>, &'static str>;
    fn get(&self, provider: &str) -> Result<Option<String>, &'static str>;
    fn set(&self, provider: &str, value: &str) -> Result<(), &'static str>;
    fn delete(&self, provider: &str) -> Result<(), &'static str>;
}

#[cfg(target_os = "macos")]
pub(crate) struct Keychain(&'static str);

#[cfg(target_os = "macos")]
pub(crate) const KEYCHAIN: Keychain = Keychain("com.cocoresearch.cocovoice.post-process");

// Security.framework's errSecItemNotFound.
#[cfg(target_os = "macos")]
const ITEM_NOT_FOUND: i32 = -25300;

#[cfg(target_os = "macos")]
impl SecretStore for Keychain {
    fn saved_providers(&self) -> Result<HashSet<String>, &'static str> {
        use security_framework::item::{ItemClass, ItemSearchOptions, Limit};

        let results = ItemSearchOptions::new()
            .class(ItemClass::generic_password())
            .service(self.0)
            .load_attributes(true)
            .load_data(false)
            .limit(Limit::All)
            .search();
        match results {
            Ok(items) => Ok(items
                .into_iter()
                .filter_map(|item| item.simplify_dict()?.remove("acct"))
                .collect()),
            Err(error) if error.code() == ITEM_NOT_FOUND => Ok(HashSet::new()),
            Err(_) => Err("keychain_list_failed"),
        }
    }

    fn get(&self, provider: &str) -> Result<Option<String>, &'static str> {
        match security_framework::passwords::get_generic_password(self.0, provider) {
            Ok(bytes) => String::from_utf8(bytes)
                .map(Some)
                .map_err(|_| "keychain_read_failed"),
            Err(error) if error.code() == ITEM_NOT_FOUND => Ok(None),
            Err(_) => Err("keychain_read_failed"),
        }
    }

    fn set(&self, provider: &str, value: &str) -> Result<(), &'static str> {
        security_framework::passwords::set_generic_password(self.0, provider, value.as_bytes())
            .map_err(|_| "keychain_write_failed")
    }

    fn delete(&self, provider: &str) -> Result<(), &'static str> {
        match security_framework::passwords::delete_generic_password(self.0, provider) {
            Ok(()) => Ok(()),
            Err(error) if error.code() == ITEM_NOT_FOUND => Ok(()),
            Err(_) => Err("keychain_delete_failed"),
        }
    }
}

fn migrate_one(store: &impl SecretStore, provider: &str, value: &str) -> Result<(), &'static str> {
    // A retry after a disk error may already have the correct item. An
    // existing different item could be newer, so keep both copies on conflict.
    match store.get(provider)? {
        Some(existing) if existing == value => return Ok(()),
        Some(_) => return Err("keychain_migration_conflict"),
        None => store.set(provider, value)?,
    }
    if store.get(provider)?.as_deref() == Some(value) {
        Ok(())
    } else {
        Err("keychain_verify_failed")
    }
}

pub(crate) fn migrate_legacy(store: &impl SecretStore, keys: &mut HashMap<String, String>) -> bool {
    let mut changed = false;
    for (provider, value) in keys.iter_mut().filter(|(_, value)| !value.is_empty()) {
        match migrate_one(store, provider, value) {
            Ok(()) => {
                value.clear();
                changed = true;
            }
            Err(code) => log::warn!("{code}"),
        }
    }
    changed
}

pub(crate) fn mask_keys(store: &impl SecretStore, keys: &mut HashMap<String, String>) {
    let saved = store.saved_providers().unwrap_or_else(|_| {
        log::warn!("keychain_list_failed");
        HashSet::new()
    });
    for (provider, value) in keys {
        if !value.is_empty() || saved.contains(provider) {
            *value = SAVED_KEY_MASK.to_string();
        }
    }
}

/// Apply the credential-store half of an explicit save or delete.
pub(crate) fn update_key_item(
    store: &impl SecretStore,
    provider: &str,
    value: &str,
) -> Result<bool, &'static str> {
    match value {
        SAVED_KEY_MASK => return Ok(false),
        "" => store.delete(provider)?,
        _ => {
            store.set(provider, value)?;
            if store.get(provider)?.as_deref() != Some(value) {
                return Err("keychain_verify_failed");
            }
        }
    }
    Ok(true)
}

/// Exercise the old in-memory save contract in the secret-store fixtures.
#[cfg(test)]
pub(crate) fn update_key(
    store: &impl SecretStore,
    legacy: &mut HashMap<String, String>,
    provider: &str,
    value: &str,
) -> Result<bool, &'static str> {
    if !update_key_item(store, provider, value)? {
        return Ok(false);
    }
    if let Some(plaintext) = legacy.get_mut(provider).filter(|value| !value.is_empty()) {
        plaintext.clear();
        return Ok(true);
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    const PROVIDER: &str = "openai";
    const CANARY: &str = "invented-f13-fixture-only";
    const OTHER: &str = "invented-f13-different-value";

    #[derive(Default)]
    struct MemoryStore {
        reads: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        lists: Cell<usize>,
        fail_list: Cell<bool>,
        values: RefCell<HashMap<String, String>>,
        fail_write: Cell<bool>,
        fail_verify: Cell<bool>,
        read_back: Cell<Option<&'static str>>,
        writes: Cell<usize>,
    }

    impl SecretStore for MemoryStore {
        fn saved_providers(&self) -> Result<HashSet<String>, &'static str> {
            self.lists.set(self.lists.get() + 1);
            if self.fail_list.get() {
                return Err("keychain_list_failed");
            }
            Ok(self.values.borrow().keys().cloned().collect())
        }

        fn get(&self, provider: &str) -> Result<Option<String>, &'static str> {
            self.reads
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if self.fail_verify.get() && self.writes.get() > 0 {
                return Err("keychain_read_failed");
            }
            if let Some(value) = self.read_back.get() {
                return Ok(Some(value.to_string()));
            }
            Ok(self.values.borrow().get(provider).cloned())
        }

        fn set(&self, provider: &str, value: &str) -> Result<(), &'static str> {
            if self.fail_write.get() {
                return Err("keychain_write_failed");
            }
            self.writes.set(self.writes.get() + 1);
            self.values
                .borrow_mut()
                .insert(provider.into(), value.into());
            Ok(())
        }

        fn delete(&self, provider: &str) -> Result<(), &'static str> {
            self.values.borrow_mut().remove(provider);
            Ok(())
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn cleanup_reads_only_the_selected_usable_provider_once() {
        use std::sync::atomic::Ordering;

        let mut settings = crate::settings::get_default_settings();
        for (provider, model, stored, expected) in [
            (PROVIDER, "fixture-model", Some(CANARY), 1),
            (PROVIDER, "fixture-model", None, 1),
            (PROVIDER, "", Some(CANARY), 0),
            ("custom", "fixture-model", None, 1),
            ("custom", "fixture-model", Some(CANARY), 1),
            (
                crate::settings::LOCAL_LLM_PROVIDER_ID,
                "fixture-model",
                Some(CANARY),
                0,
            ),
            (
                crate::settings::APPLE_INTELLIGENCE_PROVIDER_ID,
                "fixture-model",
                Some(CANARY),
                0,
            ),
            ("unknown-provider", "fixture-model", Some(CANARY), 0),
        ] {
            let store = MemoryStore::default();
            let reads = store.reads.clone();
            if let Some(value) = stored {
                store.set(provider, value).unwrap();
            }
            settings.post_process_provider_id = provider.into();
            settings
                .post_process_models
                .insert(provider.into(), model.into());
            let key = tauri::async_runtime::block_on(crate::actions::read_selected_cleanup_key(
                &settings, store,
            ))
            .unwrap();
            assert_eq!(reads.load(Ordering::Relaxed), expected, "{provider}");
            assert!(key.as_deref() == if expected == 1 { stored } else { None });
        }
    }

    #[test]
    fn migration_verifies_before_scrubbing_and_is_idempotent() {
        let store = MemoryStore::default();
        let mut settings = crate::settings::get_default_settings();
        settings
            .post_process_api_keys
            .insert(PROVIDER.into(), CANARY.into());
        assert!(migrate_legacy(&store, &mut settings.post_process_api_keys));
        assert!(store.get(PROVIDER).unwrap().as_deref() == Some(CANARY));
        assert!(settings.post_process_api_keys[PROVIDER].is_empty());
        assert!(!serde_json::to_string(&settings).unwrap().contains(CANARY));
        assert!(!migrate_legacy(&store, &mut settings.post_process_api_keys));
        assert_eq!(store.writes.get(), 1);
    }

    #[test]
    fn migration_retains_legacy_on_write_or_readback_failure_and_preserves_a_newer_item() {
        for (fail_write, fail_verify) in [(true, false), (false, true)] {
            let store = MemoryStore::default();
            store.fail_write.set(fail_write);
            store.fail_verify.set(fail_verify);
            let mut legacy = HashMap::from([(PROVIDER.into(), CANARY.into())]);
            assert!(!migrate_legacy(&store, &mut legacy));
            assert!(legacy[PROVIDER] == CANARY);
            let error = migrate_one(&store, PROVIDER, CANARY).unwrap_err();
            assert!(!error.contains(CANARY));
        }
        let store = MemoryStore::default();
        store.set(PROVIDER, OTHER).unwrap();
        let mut legacy = HashMap::from([(PROVIDER.into(), CANARY.into())]);
        assert!(!migrate_legacy(&store, &mut legacy));
        assert!(legacy[PROVIDER] == CANARY);
        assert!(store.get(PROVIDER).unwrap().as_deref() == Some(OTHER));
    }

    #[test]
    fn webview_mask_never_contains_the_canary_and_echo_does_not_replace_it() {
        let store = MemoryStore::default();
        let mut settings = crate::settings::get_default_settings();
        settings
            .post_process_api_keys
            .insert(PROVIDER.into(), CANARY.into());
        assert!(!format!("{settings:?}").contains(CANARY));
        mask_keys(&store, &mut settings.post_process_api_keys);
        assert!(settings.post_process_api_keys[PROVIDER] == SAVED_KEY_MASK);
        assert!(settings.post_process_api_keys["custom"].is_empty());
        assert!(!serde_json::to_string(&settings).unwrap().contains(CANARY));

        let mut legacy = HashMap::new();
        assert!(!update_key(&store, &mut legacy, PROVIDER, CANARY).unwrap());
        settings
            .post_process_api_keys
            .get_mut(PROVIDER)
            .unwrap()
            .clear();
        mask_keys(&store, &mut settings.post_process_api_keys);
        assert!(settings.post_process_api_keys[PROVIDER] == SAVED_KEY_MASK);
        assert!(!serde_json::to_string(&settings).unwrap().contains(CANARY));
        assert!(!update_key(&store, &mut legacy, PROVIDER, SAVED_KEY_MASK).unwrap());
        assert_eq!(store.writes.get(), 1);
        assert!(store.get(PROVIDER).unwrap().as_deref() == Some(CANARY));
        assert!(!update_key(&store, &mut legacy, PROVIDER, "").unwrap());
        assert!(store.get(PROVIDER).unwrap().is_none());
    }

    #[test]
    fn webview_mask_lists_saved_items_once_without_getting_secrets() {
        use std::sync::atomic::Ordering;

        for fail_list in [false, true] {
            let store = MemoryStore::default();
            store.set(PROVIDER, CANARY).unwrap();
            store.set("unrecognized-account", OTHER).unwrap();
            store.fail_list.set(fail_list);
            let mut keys = HashMap::from([
                (PROVIDER.into(), String::new()),
                ("legacy-fixture".into(), OTHER.into()),
                ("missing-fixture".into(), String::new()),
            ]);
            mask_keys(&store, &mut keys);

            assert_eq!(store.lists.get(), 1);
            assert_eq!(store.reads.load(Ordering::Relaxed), 0);
            assert_eq!(keys[PROVIDER], if fail_list { "" } else { SAVED_KEY_MASK });
            assert_eq!(keys["legacy-fixture"], SAVED_KEY_MASK);
            assert!(keys["missing-fixture"].is_empty());
            assert!(!keys.contains_key("unrecognized-account"));
        }
    }

    #[test]
    fn explicit_key_update_resolves_conflict_only_after_keychain_success() {
        const REPLACEMENT: &str = "invented-f13-replacement";
        for (value, fail_write, fail_verify, expected, saved) in [
            (REPLACEMENT, false, false, Ok(true), Some(REPLACEMENT)),
            ("", false, false, Ok(true), None),
            (SAVED_KEY_MASK, false, false, Ok(false), Some(OTHER)),
            (
                REPLACEMENT,
                true,
                false,
                Err("keychain_write_failed"),
                Some(OTHER),
            ),
            (
                REPLACEMENT,
                false,
                true,
                Err("keychain_read_failed"),
                Some(REPLACEMENT),
            ),
        ] {
            let store = MemoryStore::default();
            store.set(PROVIDER, OTHER).unwrap();
            store.fail_write.set(fail_write);
            store.fail_verify.set(fail_verify);
            let mut legacy = HashMap::from([
                (PROVIDER.into(), CANARY.into()),
                ("other-fixture".into(), OTHER.into()),
            ]);

            assert_eq!(update_key(&store, &mut legacy, PROVIDER, value), expected);
            assert!(legacy[PROVIDER] == if expected == Ok(true) { "" } else { CANARY });
            assert!(legacy["other-fixture"] == OTHER);
            assert!(store.values.borrow().get(PROVIDER).map(String::as_str) == saved);
        }
    }

    #[test]
    fn explicit_key_update_retains_legacy_when_readback_differs() {
        let store = MemoryStore::default();
        store.read_back.set(Some(OTHER));
        let mut legacy = HashMap::from([(PROVIDER.into(), CANARY.into())]);

        assert_eq!(
            update_key(&store, &mut legacy, PROVIDER, "invented-replacement"),
            Err("keychain_verify_failed")
        );
        assert_eq!(store.writes.get(), 1);
        assert!(legacy[PROVIDER] == CANARY);
    }

    #[test]
    fn migration_logs_the_error_code_only_and_no_key_operation_logs_values() {
        let production = include_str!("secret_store.rs")
            .split_once("\n#[cfg(test)]\nmod tests {")
            .unwrap()
            .0;
        let log_lines: Vec<_> = production
            .lines()
            .filter(|line| line.contains("log::"))
            .collect();
        assert_eq!(log_lines.len(), 2);
        assert!(log_lines[0].contains("log::warn!(\"{code}\")"));
        assert!(log_lines[1].contains("log::warn!(\"keychain_list_failed\")"));
        let invocations =
            regex::Regex::new(r"(?s)\b(?:debug|error|info|trace|warn)!\s*\(.*?\);").unwrap();
        let value_ref = regex::Regex::new(r"\b(?:api_key|legacy_key|stored_key)\b").unwrap();
        for src in [
            production,
            include_str!("settings.rs"),
            include_str!("actions.rs"),
            include_str!("shortcut/mod.rs"),
            include_str!("llm_client.rs"),
        ] {
            let body = src
                .split_once("\nmod tests {")
                .map_or(src, |(prod, _)| prod);
            assert!(invocations
                .find_iter(body)
                .all(|log| !value_ref.is_match(log.as_str())));
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "Lab-only: uses a distinct disposable Keychain service"]
    fn disposable_keychain_round_trip() {
        let store = Keychain("com.cocoresearch.cocovoice.post-process.f13-test");
        let account = format!("f13-fixture-{}", std::process::id());
        let readback = store
            .set(&account, CANARY)
            .and_then(|()| store.get(&account));
        let cleaned = store.delete(&account);
        assert!(cleaned.is_ok());
        assert!(readback.ok().flatten().as_deref() == Some(CANARY));
    }
}
