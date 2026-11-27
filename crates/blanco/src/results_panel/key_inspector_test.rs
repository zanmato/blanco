//! The key inspector against the compose Redis: a hash larger than a page
//! is read in pages, filtered, and edited from the side panel. Skipped when
//! the server is down, unless `BLANCO_RUN_DB_TESTS=1`.

use database::{DatabaseServiceTrait as _, DatabaseType};
use gpui::{AppContext as _, Entity, TestAppContext, VisualTestContext};

use super::key_inspector::{EditTarget, KeyInspector};
use crate::test_harness::{LiveServer, TestHarness};
use blanco_core::{RedisType, RedisValue};

const KEY: &str = "blanco:inspector:hash";

async fn wait_until_idle(inspector: &Entity<KeyInspector>, cx: &mut VisualTestContext) {
    for _ in 0..250 {
        cx.run_until_parked();
        if !inspector.read_with(cx, |inspector, _| inspector.loading) {
            return;
        }
        cx.executor()
            .timer(std::time::Duration::from_millis(20))
            .await;
    }
    panic!("the key inspector never finished reading");
}

#[gpui::test]
async fn a_large_hash_is_paged_filtered_and_edited(cx: &mut TestAppContext) {
    let harness = TestHarness::new(cx);
    let mut cx = VisualTestContext::from_window(harness.window_handle.into(), cx);
    let fields: Vec<String> = (0..600)
        .map(|index| format!("HSET {KEY} field{index} value{index}"))
        .collect();
    let Some(server) = LiveServer::connect(
        (DatabaseType::Redis, 6400),
        9701,
        &format!("DEL {KEY}\n{}", fields.join("\n")),
        &mut cx,
    ) else {
        return;
    };
    let database = LiveServer::login(DatabaseType::Redis).2;

    let inspected = server
        .handle
        .block_on(async {
            let connection = server
                .service
                .get_or_create_connection_by_id(server.config_id, Some(database))
                .await?;
            connection.inspect_key(Some(database), KEY).await
        })
        .expect("inspect");
    assert_eq!(inspected.key_type, RedisType::Hash);
    assert_eq!(inspected.length, Some(600));

    let config_id = server.config_id;
    let inspector = cx.update(|window, cx| {
        cx.new(|cx| KeyInspector::new(inspected, config_id, database.to_string(), None, window, cx))
    });
    let (loaded, more) = inspector.read_with(&cx, |inspector, _| {
        (
            inspector.result().value.len(),
            inspector.result().next_page.is_some(),
        )
    });
    assert!(
        loaded < 600 && more,
        "read {loaded} fields in the first page"
    );

    while inspector.read_with(&cx, |inspector, _| inspector.result().next_page.is_some()) {
        inspector.update_in(&mut cx, |inspector, window, cx| {
            inspector.load_more(window, cx)
        });
        wait_until_idle(&inspector, &mut cx).await;
    }
    assert_eq!(
        inspector.read_with(&cx, |inspector, _| inspector.result().value.len()),
        600
    );

    // The filter keeps field59 and field590 to field599.
    inspector.update_in(&mut cx, |inspector, window, cx| {
        inspector
            .filter_input
            .update(cx, |input, cx| input.set_value("field59", window, cx));
        // A value set from code sends no change event, which typing does.
        inspector.refilter(cx);
    });
    cx.run_until_parked();
    assert_eq!(
        inspector.read_with(&cx, |inspector, _| inspector.visible.len()),
        11
    );

    // Rename field7 and change its value from the side panel.
    let index = inspector.read_with(&cx, |inspector, _| {
        let RedisValue::Hash(pairs) = &inspector.result().value else {
            panic!("not a hash");
        };
        pairs
            .iter()
            .position(|(field, _)| field.shown() == "field7")
            .expect("field7")
    });
    inspector.update_in(&mut cx, |inspector, window, cx| {
        inspector.open_editor(EditTarget::Existing(index), window, cx);
        let editor = inspector.editor.as_ref().expect("side panel");
        let name = editor.name.clone().expect("field input");
        let value = editor.value.clone();
        name.update(cx, |input, cx| input.set_value("renamed", window, cx));
        value.update(cx, |input, cx| input.set_value("changed", window, cx));
        inspector.save_editor(false, window, cx);
    });
    wait_until_idle(&inspector, &mut cx).await;

    let results = server
        .try_script(&format!(
            "HGET {KEY} renamed\nHEXISTS {KEY} field7\nHLEN {KEY}"
        ))
        .expect("read back");
    let cell = |index: usize| results[index].rows[0][0].clone();
    assert_eq!(cell(0).as_deref(), Some("changed"));
    assert_eq!(cell(1).as_deref(), Some("0"));
    assert_eq!(cell(2).as_deref(), Some("600"));
    // The inspector read the key again after the edit.
    assert_eq!(
        inspector.read_with(&cx, |inspector, _| inspector.result().length),
        Some(600)
    );

    server.script(&format!("DEL {KEY}"));
}
