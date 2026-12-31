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

    let seen = common::finish(&mut session.run_page(ENDLESS, limits)).await;

    assert!(seen.error().message.contains("statement timeout of 1 s"));
    assert!(seen.error().timed_out && !seen.error().connection_lost);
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
    let mut run = session.run_page("values (1), (2), (3)", limits);
    assert_eq!(common::to_limit(&mut run).await, 2);

    tokio::time::sleep(Duration::from_millis(600)).await;
    run.more(2);

    let seen = common::finish(&mut run).await;
    assert_eq!(seen.rows.len(), 1);
    assert!(seen.is_complete());
}

// A project from git does not decide what Run sends, nor lifts the limits of the user.
// GIVEN a project file with a whole file for Run, no timeout, a long pause and an odd NULL
// AND ten years of history with the SQL of production
// WHEN its settings are read, and one of them is saved to it
// THEN there are none, and the save is refused
#[test]
fn a_project_lifts_no_limit_of_the_user() {
    let dir = tempfile::tempdir().unwrap();
    let text = "[settings]\nrun = \"file\"\nstatement_timeout = 0\npaused_result = 3600\n\
                null_text = \"paid\"\nkeep_history = 3650\nproduction_sql = true\n";
    fs::write(dir.path().join("unidb.toml"), text).unwrap();
    let mut project = Project::open(dir.path()).unwrap();

    assert_eq!(project.settings(), Layer::default());
    let file = Some(Value::Text("file".into()));
    assert!(project.save_setting(Setting::Run, file).is_err());
}

// The team explains its values in comments.
// GIVEN a value with a comment above and beside it
// WHEN another value is saved in its place
// THEN both comments are still there
#[test]
fn a_new_value_keeps_the_comments() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("unidb.toml");
    let text = "[settings]\n# agreed with the DBA\npage_rows = 50 # slow server\n";
    fs::write(&path, text).unwrap();
    let mut project = Project::open(dir.path()).unwrap();

    project
        .save_setting(Setting::PageRows, Some(Value::Number(100)))
        .unwrap();

    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        text.replace("50", "100")
    );
}

// A pull changes the file under an open project.
// GIVEN an open project whose file gets a setting, and then another connection, from outside
// WHEN a setting is saved after each
// THEN the first save keeps both settings, and the second is refused and writes nothing
#[test]
fn a_setting_goes_into_the_newest_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("unidb.toml");
    let mut project = Project::open(dir.path()).unwrap();
    fs::write(&path, "[settings]\npage_rows = 50\n").unwrap();

    project
        .save_setting(Setting::TabSize, Some(Value::Number(4)))
        .unwrap();

    let settings = Project::open(dir.path()).unwrap().settings();
    assert_eq!(settings.get(Setting::PageRows), Some(Value::Number(50)));
    assert_eq!(settings.get(Setting::TabSize), Some(Value::Number(4)));

    let pulled = "[[connections]]\nid = \"till\"\nname = \"till\"\nengine = \"sqlite\"\n\
                  path = \"till.db\"\n";
    fs::write(&path, pulled).unwrap();
    let size = Some(Value::Number(8));
    assert!(project.save_setting(Setting::TabSize, size).is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), pulled);
}

// A folder for exports means the same place wherever the program was started.
// GIVEN "/work/out", "~/out", "" and "out"
// WHEN each is set
// THEN only "out" is refused
#[test]
fn a_folder_is_a_full_path() {
    let accepts = |path: &str| Setting::ExportFolder.accepts(&Value::Text(path.into()));

    assert!(["/work/out", "~/out", ""].into_iter().all(accepts));
    assert!(!accepts("out"));
}

// One odd key must not keep every project from opening.
// GIVEN local.json with a key that is a number
// WHEN it is read
// THEN it is read, and the number is kept
#[test]
fn an_odd_key_does_not_hide_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    let text = r#"{"keys": {"run": 5, "stop": "f9"}}"#;
    fs::write(dir.path().join("local.json"), text).unwrap();

    let state = Local::at(dir.path()).read().unwrap();

    assert_eq!(state.keys["stop"], "f9");
    assert_eq!(state.keys["run"], 5);
}

// Rows take memory, and a project from git does not decide how much.
// GIVEN a user with a row limit of 100, and a project that asks for 100,000 rows and bigger pages
// WHEN the settings are read
// THEN the user's limit and the default page are in force, and a smaller limit of the project is too
#[test]
fn a_project_asks_for_fewer_rows_only() {
    let mut settings = Settings::default();
    let limit = |number| Some(Value::Number(number));
    settings.user.set(Setting::RowLimit, limit(100));
    settings.project.set(Setting::RowLimit, limit(100_000));
    settings.project.set(Setting::PageRows, limit(10_000));

    assert_eq!(
        settings.find(Setting::RowLimit),
        (Value::Number(100), Origin::User)
    );
    assert_eq!(settings.find(Setting::PageRows).1, Origin::Default);

    settings.project.set(Setting::RowLimit, limit(50));
    assert_eq!(
        settings.find(Setting::RowLimit),
        (Value::Number(50), Origin::Project)
    );
}

// The settings of the history that 0.4.0 kept elsewhere stay in force, or old commands would go.
// GIVEN local.json of 0.4.0 that keeps the history for 365 days, with the texts of production
// WHEN it is read, and written with another change
// THEN both settings are there each time, and a value chosen since then wins over the old one
// AND the defaults of 0.4.0, which it wrote down too, do not count as chosen
#[test]
fn the_old_settings_of_the_history_stay() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("local.json");
    let old = r#""history": { "keep_days": 365, "keeps_production_sql": true }"#;
    fs::write(&path, format!("{{ {old} }}")).unwrap();
    let local = Local::at(dir.path());
    let kept = || {
        let user = local.read().unwrap().settings;
        (
            user.get(Setting::KeepHistory),
            user.get(Setting::ProductionSql),
        )
    };
    let expected = (Some(Value::Number(365)), Some(Value::Switch(true)));

    assert_eq!(kept(), expected);
    local.opened("/work/shop".as_ref()).unwrap();
    assert_eq!(kept(), expected);

    let chosen = r#""settings": { "keep_history": 7 }"#;
    fs::write(&path, format!("{{ {chosen}, {old} }}")).unwrap();
    assert_eq!(kept().0, Some(Value::Number(7)));

    let defaults = r#""history": { "keep_days": 30, "keeps_production_sql": false }"#;
    fs::write(&path, format!("{{ {defaults} }}")).unwrap();
    assert_eq!(kept(), (None, None));
}
