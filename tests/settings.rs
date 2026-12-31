use std::fs;
use std::time::Duration;

use unidb::db::{Access, Limits, Session, Target};
use unidb::local::{Local, State};
use unidb::project::Project;
use unidb::settings::{Layer, Origin, Page, SPECS, Setting, Settings, Value, search};

mod common;

// The table of settings is read by the number of the setting.
// GIVEN every setting
// WHEN its row is looked up
// THEN the row is its own, and its default is a value it accepts
#[test]
fn every_setting_has_its_row() {
    for spec in &SPECS {
        assert_eq!(spec.setting.spec().name, spec.name);
        assert_eq!(spec.setting.spec().setting, spec.setting);
        let (value, origin) = Settings::default().find(spec.setting);
        assert!(spec.setting.accepts(&value), "{}", spec.name);
        assert_eq!(origin, Origin::Default);
    }
}

// The project wins over the user, for what a project may set.
// GIVEN 100 rows a page and a dark theme of the user, and a project with 50 rows and a light theme
// WHEN both are read
// THEN the page has the 50 rows of the project, and the theme is the user's
#[test]
fn a_project_wins_where_it_may() {
    let dir = tempfile::tempdir().unwrap();
    let text = "[settings]\npage_rows = 50\ntheme = \"light\"\n";
    fs::write(dir.path().join("unidb.toml"), text).unwrap();
    let mut user = Layer::default();
    user.set(Setting::PageRows, Some(Value::Number(100)));
    user.set(Setting::Theme, Some(Value::Text("dark".into())));

    let settings = Settings {
        user,
        project: Project::open(dir.path()).unwrap().settings(),
    };

    assert_eq!(
        settings.find(Setting::PageRows),
        (Value::Number(50), Origin::Project)
    );
    assert_eq!(
        settings.find(Setting::Theme),
        (Value::Text("dark".into()), Origin::User)
    );
}

// A project file gives no rights, and a wrong value in it is no value.
// GIVEN a project file with a right to write, an assistant access and values out of their range
// WHEN its settings are read
// THEN there are none
#[test]
fn a_project_file_gives_no_rights() {
    let dir = tempfile::tempdir().unwrap();
    let text = "[settings]\ncan_write = true\naccess = \"write\"\nassistant = \"all\"\n\
                approvals = { till = true }\npage_rows = 99999999\nrow_limit = -1\n\
                tab_size = \"wide\"\ndates = \"never\"\n";
    fs::write(dir.path().join("unidb.toml"), text).unwrap();

    let settings = Project::open(dir.path()).unwrap().settings();

    assert_eq!(settings, Layer::default());
}

// A setting saved to the project leaves the rest of the file as it was.
// GIVEN a project file with a comment
// WHEN the tab size is saved, and the theme is tried
// THEN the comment stays, the size is there after a new start, and the theme is refused
// AND a removed value is gone
#[test]
fn saves_a_setting_of_a_project() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("unidb.toml");
    fs::write(&path, "# ours\n").unwrap();
    let mut project = Project::open(dir.path()).unwrap();

    project
        .save_setting(Setting::TabSize, Some(Value::Number(4)))
        .unwrap();
    let theme = Some(Value::Text("dark".into()));
    assert!(project.save_setting(Setting::Theme, theme).is_err());

    assert!(fs::read_to_string(&path).unwrap().contains("# ours"));
    let mut project = Project::open(dir.path()).unwrap();
    assert_eq!(
        project.settings().get(Setting::TabSize),
        Some(Value::Number(4))
    );
    project.save_setting(Setting::TabSize, None).unwrap();
    assert_eq!(project.settings(), Layer::default());
}

// A setting survives a restart, and one of a newer version survives this one.
// GIVEN local.json with a setting this version does not know
// WHEN the theme is saved
// THEN both are in the file
#[test]
fn keeps_what_it_does_not_know() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("local.json");
    fs::write(
        &path,
        r#"{"settings": {"restore_tabs": false, "later": [1]}}"#,
    )
    .unwrap();
    let local = Local::at(dir.path());

    local
        .update(|state: &mut State| {
            state
                .settings
                .set(Setting::Theme, Some(Value::Text("dark".into())));
        })
        .unwrap();

    let user = Local::at(dir.path()).read().unwrap().settings;
    assert_eq!(user.get(Setting::Theme), Some(Value::Text("dark".into())));
    assert_eq!(user.get(Setting::RestoreTabs), Some(Value::Switch(false)));
    assert!(fs::read_to_string(&path).unwrap().contains("later"));
}

// The search does not care which page is open.
// GIVEN settings on five pages
// WHEN "size" and "TABS rest" are searched
// THEN the sizes come from two pages, and the words match in any order and case
#[test]
fn finds_a_setting_on_any_page() {
    let pages: Vec<Page> = search("size").iter().map(|spec| spec.page).collect();
    assert_eq!(pages, [Page::Appearance, Page::Appearance, Page::Editor]);

    let found: Vec<&str> = search("TABS rest").iter().map(|spec| spec.name).collect();
    assert_eq!(found, ["restore_tabs"]);
}

const ENDLESS: &str =
    "with recursive n(i) as (select 1 union all select i + 1 from n) select count(*) from n";

// A statement does not run longer than the user allowed.
// GIVEN a statement that never ends and a timeout of one second
// WHEN it runs
// THEN it stops and says why, and the next statement runs
#[tokio::test(flavor = "multi_thread")]
async fn a_long_statement_is_stopped() {
    let session = Session::open(Target::Sqlite(":memory:".into()), None, Access::Write)
        .await
        .unwrap();
    let limits = Limits {
        timeout: Some(Duration::from_secs(1)),
        ..Limits::of(10)
    };

    let seen = common::finish(&mut session.run_within(ENDLESS, limits)).await;

    assert!(seen.error().message.contains("statement timeout of 1 s"));
    assert!(common::all(&session, "select 1").await.is_complete());
}

// The time a result waits for the user is not the time of the statement.
// GIVEN a result paused at its limit for longer than the timeout
// WHEN more rows are asked for
// THEN they come
#[tokio::test(flavor = "multi_thread")]
async fn a_paused_result_does_not_time_out() {
    let session = Session::open(Target::Sqlite(":memory:".into()), None, Access::Write)
        .await
        .unwrap();
    let limits = Limits {
        timeout: Some(Duration::from_millis(300)),
        ..Limits::of(2)
    };
    let mut run = session.run_within("values (1), (2), (3)", limits);
    assert_eq!(common::to_limit(&mut run).await, 2);

    tokio::time::sleep(Duration::from_millis(600)).await;
    run.more();

    let seen = common::finish(&mut run).await;
    assert_eq!(seen.rows.len(), 1);
    assert!(seen.is_complete());
}
