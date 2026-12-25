#[test]
fn private_overlay_encoding_crosses_retired_byte_quota_and_releases_reservations() {
    for just_below_retired_threshold in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let mut database = EntityDatabase::initialize(directory.path()).unwrap();
        database.set_write_overlay_enabled(true);
        let mut transaction = database.begin(7, 11).unwrap();
        database
            .put(&mut transaction, key(0), vec![9; 512])
            .unwrap();
        database.commit(transaction).unwrap();
        let preparation = database.prepare_overlay_merge().unwrap().unwrap();
        let chunk = preparation
            .overlay
            .merge_chunk(preparation.limit, EntityDatabase::MERGE_CHUNK_ENTRIES)
            .unwrap();
        let batch_bytes = chunk
            .entries
            .iter()
            .fold(0_usize, |bytes, (key, value, _)| {
                bytes + key.capacity() + value.as_ref().map_or(0, Vec::capacity) + 64
            });
        let pressure_bytes = if just_below_retired_threshold {
            LEGACY_AGGREGATE_TRANSACTION_BYTES - batch_bytes - 1
        } else {
            LEGACY_AGGREGATE_TRANSACTION_BYTES
        };
        // Record the retired threshold without allocating a huge
        // fixture. This lease represents concurrent foreground buffers.
        let mut pressure = preparation.pin.lease();
        pressure.reserve_transaction_bytes(pressure_bytes).unwrap();
        let prepared = preparation.encode().unwrap();
        assert!(
            database
                .snapshot_pin_metrics()
                .unwrap()
                .retained_transaction_bytes
                > pressure_bytes
        );
        assert!(database.finish_overlay_merge(prepared).unwrap());
        assert_eq!(
            database
                .snapshot_pin_metrics()
                .unwrap()
                .retained_transaction_bytes,
            pressure_bytes
        );
        assert_eq!(database.overlay.read().unwrap().entries(), 0);
        drop(pressure);
        assert_eq!(database.snapshot_pin_metrics().unwrap().active_handles, 0);
        assert_eq!(
            database
                .snapshot_pin_metrics()
                .unwrap()
                .retained_transaction_bytes,
            0
        );
        let mut transaction = database.begin(7, 11).unwrap();
        database
            .put(&mut transaction, key(1), vec![8; 512])
            .unwrap();
        database.commit(transaction).unwrap();
        let prepared = database
            .prepare_overlay_merge()
            .unwrap()
            .unwrap()
            .encode()
            .unwrap();
        assert!(database.finish_overlay_merge(prepared).unwrap());
        assert_eq!(database.overlay.read().unwrap().entries(), 0);
        assert_eq!(
            database
                .snapshot_pin_metrics()
                .unwrap()
                .retained_transaction_bytes,
            0
        );
        let mut read = database.begin(7, 11).unwrap();
        assert_eq!(
            database.get(&mut read, &key(0)).unwrap(),
            Some(vec![9; 512])
        );
        assert_eq!(
            database.get(&mut read, &key(1)).unwrap(),
            Some(vec![8; 512])
        );
    }
}
