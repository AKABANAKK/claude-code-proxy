use assert_cmd::Command;
use predicates::str::contains;
use tempfile::TempDir;

#[test]
fn help_exposes_account_commands() {
    Command::cargo_bin("claude-code-proxy")
        .unwrap()
        .arg("--help")
        .assert()
        .success()
        .stdout(contains(
            "Manage Claude accounts for the Anthropic passthrough",
        ));
    Command::cargo_bin("claude-code-proxy")
        .unwrap()
        .args(["anthropic", "accounts", "--help"])
        .assert()
        .success()
        .stdout(contains("add"))
        .stdout(contains("set-priority"))
        .stdout(contains("list"))
        .stdout(contains("update"))
        .stdout(contains("remove"));
    Command::cargo_bin("claude-code-proxy")
        .unwrap()
        .args(["anthropic", "accounts", "list", "--help"])
        .assert()
        .success()
        .stdout(contains("[COLUMN:asc|desc]"))
        .stdout(contains("Defaults to the proxy's account selection order"))
        .stdout(contains("registration order"))
        .stdout(contains(
            "name, status, priority, available_at, 7d, 7d_oi, added_at",
        ));
}

#[test]
fn corrupt_accounts_file_is_not_treated_as_empty_or_overwritten() {
    let config = TempDir::new().unwrap();
    let directory = config.path().join("anthropic");
    std::fs::create_dir_all(&directory).unwrap();
    let file = directory.join("accounts.json");
    for content in [r#"{"accounts":["#, r#"{"accounts":"invalid"}"#] {
        std::fs::write(&file, content).unwrap();

        for args in [
            ["list"].as_slice(),
            ["update"].as_slice(),
            ["add", "new"].as_slice(),
        ] {
            Command::cargo_bin("claude-code-proxy")
                .unwrap()
                .env("CCP_CONFIG_DIR", config.path())
                .args(["anthropic", "accounts"])
                .args(args)
                .write_stdin("sk-ant-oat-test-new\n")
                .assert()
                .failure()
                .stderr(contains("accounts.json"));
            assert_eq!(std::fs::read_to_string(&file).unwrap(), content);
        }
    }
}

fn anthropic_accounts_command(
    config_dir: &TempDir,
    args: &[&str],
) -> Result<Command, Box<dyn std::error::Error>> {
    let mut cmd = match std::env::var_os("CCP_ACCOUNTS_TEST_BIN") {
        Some(path) => Command::new(path),
        None => Command::cargo_bin("claude-code-proxy")?,
    };
    cmd.args(["anthropic", "accounts"]);
    cmd.args(args);
    cmd.env("CCP_CONFIG_DIR", config_dir.path());
    cmd.env("XDG_STATE_HOME", config_dir.path());
    cmd.env("LOCALAPPDATA", config_dir.path());
    Ok(cmd)
}

fn register_list_fixture(config: &TempDir, names: &[&str]) {
    let directory = config.path().join("anthropic");
    std::fs::create_dir_all(&directory).unwrap();
    let accounts: Vec<_> = names
        .iter()
        .map(|name| serde_json::json!({"name": name, "token": "private-test-token", "addedAt": 0}))
        .collect();
    std::fs::write(
        directory.join("accounts.json"),
        serde_json::to_vec(&serde_json::json!({"accounts": accounts})).unwrap(),
    )
    .unwrap();
}

fn list_usage_directory(config: &TempDir) -> std::path::PathBuf {
    config.path().join("claude-code-proxy/anthropic/accounts")
}

fn write_list_usage(config: &TempDir, name: &str, snapshot: serde_json::Value) {
    let directory = list_usage_directory(config);
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(
        directory.join(format!("{name}.json")),
        serde_json::to_vec(&snapshot).unwrap(),
    )
    .unwrap();
}

fn list_output(config: &TempDir) -> String {
    let output = anthropic_accounts_command(config, &["list"])
        .unwrap()
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(!stdout.contains("private-test-token"));
    stdout
}

fn listed_account(output: &str, name: &str) -> String {
    output
        .lines()
        .find(|line| {
            line.split_once(". ")
                .and_then(|(_, account)| account.strip_prefix(name))
                .is_some_and(|remaining| remaining.trim_start().starts_with('['))
        })
        .unwrap()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn listed_account_names(output: &str) -> Vec<&str> {
    output
        .lines()
        .filter_map(|line| line.split_once(". "))
        .map(|(_, row)| row.split_whitespace().next().unwrap())
        .collect()
}

fn listed_cell<'a>(output: &'a str, name: &str, column: &str) -> &'a str {
    let header = output
        .lines()
        .find(|line| line.starts_with("name "))
        .unwrap();
    let index = header
        .split_whitespace()
        .position(|name| name == column)
        .unwrap();
    let row = output
        .lines()
        .find(|line| {
            line.split_once(". ")
                .and_then(|(_, account)| account.strip_prefix(name))
                .is_some_and(|remaining| remaining.trim_start().starts_with('['))
        })
        .unwrap();
    row.split("  ")
        .map(str::trim)
        .filter(|cell| !cell.is_empty())
        .nth(index)
        .unwrap()
}

#[test]
fn list_rejects_an_unsupported_sort_order() {
    let config = TempDir::new().unwrap();
    for sort in [
        "name",
        "name:invalid",
        "missing:asc",
        "5h:asc",
        "5h:desc",
        "name:asc:desc",
        ":asc",
    ] {
        anthropic_accounts_command(&config, &["list", sort])
            .unwrap()
            .assert()
            .code(2)
            .stderr(contains("invalid value"))
            .stderr(contains("<column>:asc or <column>:desc"))
            .stderr(contains(
                "name, status, priority, available_at, 7d, 7d_oi, added_at",
            ));
    }
    assert!(!config.path().join("anthropic/accounts.json").exists());
    assert!(!list_usage_directory(&config).exists());
}

#[test]
fn account_priorities_support_legacy_files_and_stable_numeric_sorting() {
    let config = TempDir::new().unwrap();
    register_list_fixture(&config, &["legacy", "peer"]);
    assert_eq!(
        listed_cell(&list_output(&config), "legacy", "priority"),
        "0"
    );
    anthropic_accounts_command(&config, &["add", "primary", "--priority", "100"])
        .unwrap()
        .write_stdin("test-token-primary\n")
        .assert()
        .success();
    anthropic_accounts_command(&config, &["add", "reserve"])
        .unwrap()
        .write_stdin("test-token-reserve\n")
        .assert()
        .success();
    let registry = config.path().join("anthropic/accounts.json");
    let before: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&registry).unwrap()).unwrap();
    // Independent processes must retain both edits to the shared registry.
    std::thread::scope(|scope| {
        for name in ["legacy", "peer"] {
            let config = &config;
            scope.spawn(move || {
                anthropic_accounts_command(config, &["set-priority", name, "20"])
                    .unwrap()
                    .assert()
                    .success();
            });
        }
    });
    let bytes = std::fs::read(&registry).unwrap();
    let mut expected = before;
    expected["accounts"][0]["priority"] = 20.into();
    expected["accounts"][1]["priority"] = 20.into();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
        expected
    );
    for (args, order) in [
        (vec!["list"], ["primary", "legacy", "peer", "reserve"]),
        (
            vec!["list", "priority:desc"],
            ["primary", "legacy", "peer", "reserve"],
        ),
        (
            vec!["list", "priority:asc"],
            ["reserve", "legacy", "peer", "primary"],
        ),
    ] {
        let result = anthropic_accounts_command(&config, &args)
            .unwrap()
            .output()
            .unwrap();
        assert!(result.status.success());
        let stdout = String::from_utf8(result.stdout).unwrap();
        assert_eq!(listed_account_names(&stdout), order);
        for (name, priority) in [
            ("primary", "100"),
            ("legacy", "20"),
            ("peer", "20"),
            ("reserve", "0"),
        ] {
            assert_eq!(listed_cell(&stdout, name, "priority"), priority);
        }
    }
    for value in ["-1", "101", "256", "1.5"] {
        for args in [
            vec!["set-priority", "legacy", value],
            vec!["add", "bad", "--priority", value],
        ] {
            anthropic_accounts_command(&config, &args)
                .unwrap()
                .assert()
                .code(2);
        }
    }
    anthropic_accounts_command(&config, &["set-priority", "missing", "10"])
        .unwrap()
        .assert()
        .code(2)
        .stderr(contains("not registered"));
    assert_eq!(std::fs::read(registry).unwrap(), bytes);
}

#[test]
fn list_sorts_each_availability_group_in_both_directions() {
    let config = TempDir::new().unwrap();
    let names = ["bravo", "unknown", "alpha", "tie", "charlie", "invalid"];
    register_list_fixture(&config, &names);
    let registry = config.path().join("anthropic/accounts.json");
    let mut registrations: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&registry).unwrap()).unwrap();
    for (account, (added_at, priority)) in registrations["accounts"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .zip([
            (5000, 100),
            (2000, 0),
            (6000, 100),
            (6000, 0),
            (1000, 100),
            (4000, 50),
        ])
    {
        account["addedAt"] = serde_json::json!(added_at);
        account["priority"] = serde_json::json!(priority);
    }
    std::fs::write(&registry, serde_json::to_vec(&registrations).unwrap()).unwrap();
    let registrations = std::fs::read(&registry).unwrap();
    let reset = 4102444800_u64;
    for (name, active, weekly, weekly_oi, delay) in [
        ("bravo", false, Some(0.2), 1.01, 300),
        ("alpha", true, None, 0.2, 0),
        ("tie", false, Some(0.8), 0.2, 0),
        ("charlie", false, Some(0.1), 1.05, 100),
    ] {
        write_list_usage(
            &config,
            name,
            serde_json::json!({
                "account": name, "active": active, "eligible": weekly_oi < 0.98,
                "windows": {
                    "7d": {"utilization": weekly, "resetAtUnixSecs": reset + delay},
                    "7d_oi": {"utilization": weekly_oi, "resetAtUnixSecs": reset + delay}
                }
            }),
        );
    }
    write_list_usage(
        &config,
        "invalid",
        serde_json::json!({
            "account": "invalid", "invalid": true,
            "windows": {"7d_oi": {"utilization": -1}, "7d": {"utilization": "bad"}}
        }),
    );
    let default_output = list_output(&config);
    let use_order = ["alpha", "tie", "unknown", "charlie", "bravo", "invalid"];
    assert_eq!(listed_account_names(&default_output), use_order);
    assert_eq!(
        default_output
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .collect::<Vec<_>>(),
        [
            "name",
            "status",
            "priority",
            "available_at",
            "7d",
            "7d_oi",
            "added_at"
        ]
    );
    for (sort, expected) in [
        (
            "name:asc",
            ["alpha", "tie", "bravo", "charlie", "invalid", "unknown"],
        ),
        (
            "name:desc",
            ["tie", "alpha", "unknown", "invalid", "charlie", "bravo"],
        ),
        (
            "status:asc",
            ["tie", "alpha", "bravo", "charlie", "unknown", "invalid"],
        ),
        (
            "status:desc",
            ["alpha", "tie", "invalid", "unknown", "bravo", "charlie"],
        ),
        (
            "priority:asc",
            ["tie", "alpha", "unknown", "invalid", "bravo", "charlie"],
        ),
        (
            "priority:desc",
            ["alpha", "tie", "bravo", "charlie", "invalid", "unknown"],
        ),
        (
            "available_at:asc",
            ["alpha", "tie", "charlie", "bravo", "unknown", "invalid"],
        ),
        (
            "available_at:desc",
            ["alpha", "tie", "bravo", "charlie", "unknown", "invalid"],
        ),
        (
            "7d:asc",
            ["tie", "alpha", "charlie", "bravo", "unknown", "invalid"],
        ),
        (
            "7d:desc",
            ["tie", "alpha", "bravo", "charlie", "unknown", "invalid"],
        ),
        (
            "7d_oi:asc",
            ["alpha", "tie", "bravo", "charlie", "unknown", "invalid"],
        ),
        (
            "7d_oi:desc",
            ["alpha", "tie", "charlie", "bravo", "unknown", "invalid"],
        ),
        (
            "added_at:asc",
            ["alpha", "tie", "charlie", "unknown", "invalid", "bravo"],
        ),
        (
            "added_at:desc",
            ["alpha", "tie", "bravo", "invalid", "unknown", "charlie"],
        ),
    ] {
        let output = anthropic_accounts_command(&config, &["list", sort])
            .unwrap()
            .output()
            .unwrap();
        assert!(output.status.success(), "{sort}: {output:?}");
        let output = String::from_utf8(output.stdout).unwrap();
        assert_eq!(output.lines().count(), names.len() + 1, "{sort}");
        assert_eq!(listed_account_names(&output), expected, "{sort}");
        assert!(!output.contains("private-test-token"));
    }
    assert_eq!(std::fs::read(registry).unwrap(), registrations);
    assert_eq!(listed_account_names(&list_output(&config)), use_order);
}

#[test]
fn update_without_registered_accounts_does_not_contact_upstream_or_create_usage() {
    let config = TempDir::new().unwrap();
    anthropic_accounts_command(&config, &["update"])
        .unwrap()
        .env("CCP_ANTHROPIC_BASE_URL", "not-a-valid-upstream-url")
        .assert()
        .success()
        .stdout(contains("No Claude accounts registered"));
    assert!(!list_usage_directory(&config).exists());
}

#[test]
fn list_shows_selection_reset_wait_and_remaining_usage_percentages() {
    let config = TempDir::new().unwrap();
    register_list_fixture(&config, &["current", "waiting", "spare", "unknown"]);
    write_list_usage(
        &config,
        "current",
        serde_json::json!({
            "account": "current", "active": true, "eligible": true,
            "windows": {
                "5h": {"utilization": 0.1234},
                "7d": {"utilization": 0.5678},
                "7d_oi": {"utilization": 0.07}
            }
        }),
    );
    write_list_usage(
        &config,
        "waiting",
        serde_json::json!({
            "account": "waiting", "active": true, "eligible": false,
            "blockedUntilUnixSecs": 4102444800_u64,
            "windows": {"7d_oi": {"utilization": 1.01}, "7d": {"utilization": 0.3}}
        }),
    );
    write_list_usage(
        &config,
        "spare",
        serde_json::json!({
            "account": "spare", "active": false, "eligible": true,
            "windows": {"5h": {"utilization": 0.4}, "7d": {"utilization": 0.8}}
        }),
    );

    let stdout = list_output(&config);
    assert_eq!(
        listed_account_names(&stdout),
        ["current", "spare", "unknown", "waiting"]
    );
    let current = listed_account(&stdout, "current");
    assert!(current.contains("[稼働中]"));
    assert!(!current.contains("12.3%"));
    assert_eq!(listed_cell(&stdout, "current", "7d"), "56.78% (reset --)");
    assert_eq!(listed_cell(&stdout, "current", "7d_oi"), "7.0% (reset --)");
    let waiting = listed_account(&stdout, "waiting");
    assert!(waiting.contains("[リセット待ち]"));
    assert_eq!(listed_cell(&stdout, "waiting", "7d"), "30.0% (reset --)");
    let spare = listed_account(&stdout, "spare");
    assert!(spare.contains("[残あり]"));
    assert_eq!(listed_cell(&stdout, "spare", "7d"), "80.0% (reset --)");
    assert_eq!(listed_cell(&stdout, "spare", "7d_oi"), "-- (reset --)");
    let unknown = listed_account(&stdout, "unknown");
    assert!(unknown.contains("[未確認]"));
    for column in ["7d", "7d_oi"] {
        assert_eq!(listed_cell(&stdout, "unknown", column), "-- (reset --)");
    }
}

#[test]
fn list_checks_all_reported_windows_and_ignores_missing_five_hour_usage() {
    let config = TempDir::new().unwrap();
    register_list_fixture(
        &config,
        &[
            "session",
            "weekly",
            "weekly_ready",
            "session_without_fable",
            "fable_with_session",
            "fable",
            "unknown",
        ],
    );
    let reset = 4102444800_u64;
    for (name, windows) in [
        (
            "session",
            serde_json::json!({
                "5h": {"utilization": 0.2, "resetAtUnixSecs": reset},
                "7d": {"utilization": 1.0, "resetAtUnixSecs": reset},
                "7d_oi": {"utilization": 0.2, "resetAtUnixSecs": reset}
            }),
        ),
        (
            "fable_with_session",
            serde_json::json!({
                "5h": {"utilization": 0.2, "resetAtUnixSecs": reset},
                "7d": {"utilization": 0.2, "resetAtUnixSecs": reset},
                "7d_oi": {"utilization": 0.99, "resetAtUnixSecs": reset}
            }),
        ),
        (
            "weekly",
            serde_json::json!({
                "5h": null,
                "7d": {"utilization": 0.99, "resetAtUnixSecs": reset}
            }),
        ),
        (
            "weekly_ready",
            serde_json::json!({
                "7d": {"utilization": 0.2, "resetAtUnixSecs": reset}
            }),
        ),
        (
            "session_without_fable",
            serde_json::json!({
                "5h": {"utilization": 0.2, "resetAtUnixSecs": reset},
                "7d": {"utilization": 0.3, "resetAtUnixSecs": reset},
                "7d_oi": null
            }),
        ),
        (
            "fable",
            serde_json::json!({
                "7d": {"utilization": 0.2, "resetAtUnixSecs": reset},
                "7d_oi": {"utilization": 0.99, "resetAtUnixSecs": reset}
            }),
        ),
        (
            "unknown",
            serde_json::json!({"5h": null, "7d": null, "7d_oi": null}),
        ),
    ] {
        write_list_usage(
            &config,
            name,
            serde_json::json!({
                "account": name, "active": false, "eligible": true, "windows": windows
            }),
        );
    }
    let output = anthropic_accounts_command(&config, &["list"])
        .unwrap()
        .env("TZ", "UTC")
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    for name in ["weekly_ready", "session_without_fable"] {
        assert!(listed_account(&stdout, name).contains("[残あり]"));
        assert_eq!(listed_cell(&stdout, name, "available_at"), "今すぐ");
    }
    for name in ["session", "weekly", "fable_with_session", "fable"] {
        assert!(listed_account(&stdout, name).contains("[リセット待ち]"));
        assert_eq!(
            listed_cell(&stdout, name, "available_at"),
            "2100/01/01 00:00"
        );
    }
    assert_eq!(
        listed_cell(&stdout, "weekly_ready", "7d_oi"),
        "-- (reset --)"
    );
    assert_eq!(
        listed_cell(&stdout, "session_without_fable", "7d_oi"),
        "-- (reset --)"
    );
    assert!(listed_account(&stdout, "unknown").contains("[未確認]"));
    assert_eq!(listed_cell(&stdout, "unknown", "available_at"), "不明");
}

#[test]
fn list_ignores_old_five_hour_blocks_and_keeps_weekly_and_retry_deadlines() {
    let config = TempDir::new().unwrap();
    let names = ["ready", "weekly", "retry", "old_429"];
    register_list_fixture(&config, &names);
    for name in names {
        let mut snapshot = serde_json::json!({
            "account": name, "eligible": false, "switchThreshold": 0.95,
            "lastResponseStatus": 200, "blockedUntilUnixSecs": 4102531200_u64,
            "retryAfterUntilUnixSecs": null,
            "windows": {
                "5h": {"utilization": 0.96, "resetAtUnixSecs": 4102531200_u64},
                "7d": {"utilization": 0.2, "resetAtUnixSecs": 4102444800_u64}
            }
        });
        if name == "weekly" {
            snapshot["windows"]["7d"]["utilization"] = serde_json::json!(1.0);
        } else if name == "retry" {
            snapshot["lastResponseStatus"] = serde_json::json!(429);
            snapshot["retryAfterUntilUnixSecs"] = serde_json::json!(4102444800_u64);
        }
        if name == "old_429" {
            snapshot
                .as_object_mut()
                .unwrap()
                .remove("retryAfterUntilUnixSecs");
            snapshot["lastResponseStatus"] = serde_json::json!(429);
            snapshot["lastResponseAtUnixMicros"] = serde_json::json!(1_000_000);
        }
        write_list_usage(&config, name, snapshot);
    }
    let output = anthropic_accounts_command(&config, &["list"])
        .unwrap()
        .env("TZ", "UTC")
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(listed_cell(&stdout, "old_429", "available_at"), "今すぐ");
    assert_eq!(listed_cell(&stdout, "ready", "status"), "[残あり]");
    assert_eq!(listed_cell(&stdout, "ready", "available_at"), "今すぐ");
    assert_eq!(
        listed_cell(&stdout, "weekly", "available_at"),
        "2100/01/01 00:00"
    );
    assert_eq!(listed_cell(&stdout, "retry", "status"), "[リセット待ち]");
    assert_eq!(listed_cell(&stdout, "retry", "available_at"), "不明");
}

#[test]
fn list_defaults_to_use_order_and_supports_explicit_available_at_sort() {
    let config = TempDir::new().unwrap();
    let registration_order = [
        "weekly",
        "unknown",
        "later",
        "multi",
        "ready",
        "early",
        "invalid",
        "missing_reset",
        "expired",
        "retry",
        "same",
        "custom",
    ];
    register_list_fixture(&config, &registration_order);
    let registry = config.path().join("anthropic/accounts.json");
    let registrations = std::fs::read(&registry).unwrap();
    let first_reset = 4102444800_u64;
    for (name, snapshot) in [
        (
            "weekly",
            serde_json::json!({
                "blockedUntilUnixSecs": first_reset, "eligible": false,
                "windows": {
                    "7d_oi": {"utilization": 0.0, "resetAtUnixSecs": first_reset},
                    "7d": {"utilization": 1.02, "resetAtUnixSecs": first_reset + 86400}
                }
            }),
        ),
        (
            "later",
            serde_json::json!({
                "eligible": false,
                "windows": {"7d_oi": {"utilization": 1.0, "resetAtUnixSecs": first_reset + 3600}}
            }),
        ),
        (
            "multi",
            serde_json::json!({
                "blockedUntilUnixSecs": first_reset, "eligible": false,
                "windows": {
                    "7d": {"utilization": 0.5, "resetAtUnixSecs": first_reset + 86400},
                    "7d_oi": {"utilization": 0.99, "resetAtUnixSecs": first_reset + 7200}
                }
            }),
        ),
        (
            "ready",
            serde_json::json!({"active": true, "eligible": true, "windows": {"7d_oi": {"utilization": 0.2}}}),
        ),
        (
            "early",
            serde_json::json!({
                "eligible": false,
                "windows": {
                    "7d_oi": {"utilization": 0.98, "resetAtUnixSecs": first_reset},
                    "7d": {"utilization": 0.5, "resetAtUnixSecs": first_reset + 172800}
                }
            }),
        ),
        (
            "invalid",
            serde_json::json!({"invalid": true, "active": true}),
        ),
        (
            "missing_reset",
            serde_json::json!({"eligible": false, "windows": {
                "7d_oi": {"utilization": 1.0},
                "7d": {"utilization": 1.0, "resetAtUnixSecs": first_reset}
            }}),
        ),
        (
            "expired",
            serde_json::json!({
                "eligible": false, "blockedUntilUnixSecs": 1,
                "windows": {
                    "7d_oi": {"utilization": 1.0, "resetAtUnixSecs": 1},
                    "7d": {"utilization": 0.4, "resetAtUnixSecs": first_reset}
                }
            }),
        ),
        (
            "retry",
            serde_json::json!({"eligible": false, "lastResponseStatus": 429, "blockedUntilUnixSecs": first_reset}),
        ),
        (
            "same",
            serde_json::json!({
                "eligible": false,
                "windows": {"7d_oi": {"utilization": 1.0, "resetAtUnixSecs": first_reset + 3600}}
            }),
        ),
        (
            "custom",
            serde_json::json!({
                "switchThreshold": 0.9, "eligible": true,
                "windows": {"7d_oi": {"utilization": 0.95, "resetAtUnixSecs": first_reset + 5400}}
            }),
        ),
    ] {
        let mut snapshot = snapshot;
        snapshot["account"] = serde_json::json!(name);
        write_list_usage(&config, name, snapshot);
    }
    let default_output = list_output(&config);
    let use_order = [
        "ready",
        "expired",
        "unknown",
        "early",
        "retry",
        "later",
        "same",
        "custom",
        "multi",
        "weekly",
        "missing_reset",
        "invalid",
    ];
    assert_eq!(listed_account_names(&default_output), use_order);
    assert_eq!(default_output.lines().count(), registration_order.len() + 1);
    let output = anthropic_accounts_command(&config, &["list", "available_at:asc"])
        .unwrap()
        .env("TZ", "UTC")
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(
        listed_account_names(&stdout),
        [
            "ready",
            "expired",
            "early",
            "later",
            "same",
            "custom",
            "multi",
            "weekly",
            "unknown",
            "missing_reset",
            "retry",
            "invalid",
        ]
    );
    for name in ["ready", "expired"] {
        assert_eq!(listed_cell(&stdout, name, "available_at"), "今すぐ");
    }
    for (name, reset) in [
        ("early", "2100/01/01 00:00"),
        ("later", "2100/01/01 01:00"),
        ("custom", "2100/01/01 01:30"),
        ("multi", "2100/01/01 02:00"),
        ("weekly", "2100/01/02 00:00"),
    ] {
        assert_eq!(listed_cell(&stdout, name, "available_at"), reset);
    }
    for name in ["unknown", "missing_reset", "retry"] {
        assert_eq!(listed_cell(&stdout, name, "available_at"), "不明");
    }
    assert_eq!(listed_cell(&stdout, "invalid", "available_at"), "要再認証");
    assert_eq!(stdout.lines().count(), registration_order.len() + 1);
    assert_eq!(std::fs::read(registry).unwrap(), registrations);
    assert_eq!(listed_account_names(&list_output(&config)), use_order);
}

#[test]
fn list_rechecks_old_thresholds_and_expires_exhausted_usage_without_a_reset() {
    let config = TempDir::new().unwrap();
    register_list_fixture(&config, &["old-limit", "elapsed", "partial", "ready"]);
    for (name, windows) in [
        (
            "old-limit",
            serde_json::json!({"7d_oi":{"utilization":0.98,"resetAtUnixSecs":4102444800_u64}}),
        ),
        (
            "elapsed",
            serde_json::json!({"7d":{"utilization":0.99,"observedAtUnixSecs":1}}),
        ),
        (
            "partial",
            serde_json::json!({"7d":{"utilization":0.98,"observedAtUnixSecs":1},"7d_oi":{"utilization":0.15}}),
        ),
        ("ready", serde_json::json!({"7d":{"utilization":0.75}})),
    ] {
        write_list_usage(
            &config,
            name,
            serde_json::json!({
                "account":name, "eligible":true, "switchThreshold":1.0, "windows":windows
            }),
        );
    }
    let output = list_output(&config);
    assert_eq!(
        listed_account_names(&output),
        ["ready", "partial", "elapsed", "old-limit"]
    );
    assert_eq!(listed_cell(&output, "elapsed", "status"), "[未確認]");
    assert!(listed_cell(&output, "partial", "7d").starts_with("98.0%*"));
    assert_eq!(
        listed_cell(&output, "old-limit", "status"),
        "[リセット待ち]"
    );
}

#[test]
fn default_list_follows_circular_ties_and_displays_the_earliest_recovery() {
    let config = TempDir::new().unwrap();
    let names = ["first", "second", "third", "fourth"];
    register_list_fixture(&config, &names);
    let order = || {
        let out = anthropic_accounts_command(&config, &["list"])
            .unwrap()
            .env("CCP_ANTHROPIC_ACTIVE_ACCOUNT", "third")
            .output()
            .unwrap();
        assert!(out.status.success());
        let stdout = String::from_utf8(out.stdout).unwrap();
        listed_account_names(&stdout)
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    assert_eq!(order(), ["third", "fourth", "first", "second"]);
    write_list_usage(
        &config,
        "second",
        serde_json::json!({"account":"second","active":true}),
    );
    assert_eq!(order(), ["second", "third", "fourth", "first"]);

    let early = 4102444800_u64;
    for (name, until) in [("first", early + 60), ("second", early), ("third", early)] {
        write_list_usage(
            &config,
            name,
            serde_json::json!({
                "account":name, "active":name=="third", "retryAfterUntilUnixSecs":until,
                "windows":{"7d":{"utilization":0.1}}
            }),
        );
    }
    write_list_usage(
        &config,
        "fourth",
        serde_json::json!({"account":"fourth","invalid":true}),
    );
    assert_eq!(order(), ["second", "third", "first", "fourth"]);
}

#[test]
fn list_reads_legacy_selection_and_does_not_override_explicit_inactive_state() {
    let config = TempDir::new().unwrap();
    register_list_fixture(&config, &["legacy"]);
    let snapshot = serde_json::json!({
        "account": "legacy", "eligible": true, "windows": {"7d": {"utilization": 0.4}}
    });
    write_list_usage(&config, "legacy", snapshot.clone());
    let log = config.path().join("claude-code-proxy/proxy.log");
    let selected = serde_json::json!({
        "service": "anthropic", "msg": "anthropic_account_selected",
        "fields": {"account": "legacy"}
    });
    let unrelated = serde_json::json!({
        "service": "anthropic", "msg": "anthropic_account_selected",
        "fields": {"account": "unregistered"}
    });
    let other_pool = serde_json::json!({
        "service": "anthropic", "msg": "anthropic_accounts_refresh_started",
        "fields": {"loadedAccountCount": 2}
    });
    std::fs::write(
        &log,
        format!("invalid log line\n{selected}\n{unrelated}\n{other_pool}\n"),
    )
    .unwrap();
    assert!(listed_account(&list_output(&config), "legacy").contains("[稼働中]"));

    let mut inactive = snapshot.clone();
    inactive["active"] = serde_json::json!(false);
    write_list_usage(&config, "legacy", inactive);
    assert!(listed_account(&list_output(&config), "legacy").contains("[残あり]"));

    write_list_usage(&config, "legacy", snapshot);
    let startup = serde_json::json!({
        "service": "anthropic", "msg": "anthropic_accounts_refresh_started"
    });
    std::fs::write(&log, format!("{selected}\n{startup}\n")).unwrap();
    assert!(listed_account(&list_output(&config), "legacy").contains("[残あり]"));
}

#[test]
fn list_expires_blocks_preserves_old_usage_and_identifies_invalid_credentials() {
    let config = TempDir::new().unwrap();
    register_list_fixture(&config, &["recovered", "invalid", "old"]);
    write_list_usage(
        &config,
        "recovered",
        serde_json::json!({
            "account": "recovered", "active": false, "eligible": false,
            "blockedUntilUnixSecs": 1,
            "windows": {
                "5h": {"utilization": 1.0, "resetAtUnixSecs": 1},
                "7d": {"utilization": 0.4, "resetAtUnixSecs": 4102444800_u64},
                "7d_oi": {"utilization": 1.0, "resetAtUnixSecs": 1}
            }
        }),
    );
    write_list_usage(
        &config,
        "invalid",
        serde_json::json!({"account": "invalid", "active": true, "invalid": true}),
    );
    write_list_usage(
        &config,
        "old",
        serde_json::json!({
            "account": "old", "active": false,
            "windows": {"5h": {"utilization": 0.2, "resetAtUnixSecs": 1}}
        }),
    );

    let stdout = list_output(&config);
    let recovered = listed_account(&stdout, "recovered");
    assert!(recovered.contains("[残あり]"));
    assert!(listed_cell(&stdout, "recovered", "7d_oi").starts_with("100.0%* (reset "));
    assert!(listed_cell(&stdout, "recovered", "7d").starts_with("40.0% (reset "));
    assert!(listed_account(&stdout, "invalid").contains("[認証無効]"));
    assert!(listed_account(&stdout, "old").contains("[未確認]"));
    assert_eq!(stdout.lines().count(), 4);
}

#[test]
fn list_does_not_use_corrupt_or_mismatched_account_usage() {
    let config = TempDir::new().unwrap();
    register_list_fixture(&config, &["corrupt", "mismatched", "spare"]);
    write_list_usage(
        &config,
        "mismatched",
        serde_json::json!({"account": "other"}),
    );
    std::fs::write(
        list_usage_directory(&config).join("corrupt.json"),
        "{broken",
    )
    .unwrap();
    write_list_usage(
        &config,
        "spare",
        serde_json::json!({
            "account": "spare", "active": false, "windows": {"7d": {"utilization": 0.0}}
        }),
    );
    let stdout = list_output(&config);
    for name in ["corrupt", "mismatched"] {
        let row = listed_account(&stdout, name);
        assert!(row.contains("[未確認]"));
        for column in ["7d", "7d_oi"] {
            assert_eq!(listed_cell(&stdout, name, column), "-- (reset --)");
        }
    }
    let spare = listed_account(&stdout, "spare");
    assert!(spare.contains("[残あり]"));
    assert_eq!(listed_cell(&stdout, "spare", "available_at"), "今すぐ");
    assert!(listed_cell(&stdout, "spare", "7d").starts_with("0.0% (reset "));
}

#[test]
fn anthropic_accounts_add_list_remove_round_trip() -> Result<(), Box<dyn std::error::Error>> {
    let temp = TempDir::new()?;

    anthropic_accounts_command(&temp, &["add", "second"])?
        .write_stdin("sk-ant-oat-test-second\n")
        .assert()
        .success()
        .stdout(contains("Registered account second (1 accounts)"));

    let output = anthropic_accounts_command(&temp, &["list"])?.output()?;
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout)?;
    assert!(stdout.contains("1. second"));
    assert!(!stdout.contains("sk-ant-oat-test-second"));

    anthropic_accounts_command(&temp, &["remove", "second"])?
        .assert()
        .success()
        .stdout(contains("Removed account second"));

    anthropic_accounts_command(&temp, &["list"])?
        .assert()
        .success()
        .stdout(contains("No Claude accounts registered"));
    Ok(())
}

#[test]
fn anthropic_accounts_reject_duplicate_and_unknown_names() -> Result<(), Box<dyn std::error::Error>>
{
    let temp = TempDir::new()?;

    anthropic_accounts_command(&temp, &["add", "second"])?
        .write_stdin("sk-ant-oat-test-second\n")
        .assert()
        .success();

    anthropic_accounts_command(&temp, &["add", "second"])?
        .write_stdin("sk-ant-oat-test-other\n")
        .assert()
        .failure()
        .code(2);

    anthropic_accounts_command(&temp, &["remove", "missing"])?
        .assert()
        .failure()
        .code(2);
    Ok(())
}

#[test]
fn read_only_commands_do_not_create_or_overwrite_usage_snapshots() {
    for existing in [true, false] {
        let config = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let registrations = config.path().join("anthropic");
        std::fs::create_dir_all(&registrations).unwrap();
        let accounts: Vec<_> = ["first", "second", "third", "forth", "five", "six"]
            .into_iter()
            .map(|name| {
                serde_json::json!({
                    "name": name, "token": format!("test-token-{name}"), "addedAt": 0
                })
            })
            .collect();
        std::fs::write(
            registrations.join("accounts.json"),
            serde_json::to_vec(&serde_json::json!({"accounts": accounts})).unwrap(),
        )
        .unwrap();
        let usage = state.path().join("claude-code-proxy/anthropic/accounts");
        let snapshot = usage.join("first.json");
        let original = r#"{"account":"first","windows":{"5h":{"utilization":0.64,"resetAtUnixSecs":4102444800}}}"#;
        if existing {
            std::fs::create_dir_all(&usage).unwrap();
            std::fs::write(&snapshot, original).unwrap();
        }

        for args in [
            vec!["models"],
            vec!["models", "--full"],
            vec!["kimi", "auth", "status"],
            vec!["anthropic", "accounts", "list"],
            vec!["anthropic", "accounts", "list", "name:asc"],
            vec!["anthropic", "accounts", "list", "available_at:desc"],
            vec!["anthropic", "accounts", "list", "7d:desc"],
        ] {
            let output = Command::cargo_bin("claude-code-proxy")
                .unwrap()
                .env("CCP_CONFIG_DIR", config.path())
                .env("XDG_STATE_HOME", state.path())
                .env("LOCALAPPDATA", state.path())
                .args(&args)
                .output()
                .unwrap();
            assert_eq!(
                output.status.code(),
                Some(if args[0] == "kimi" { 1 } else { 0 })
            );
            if existing {
                assert_eq!(
                    std::fs::read_to_string(&snapshot).unwrap(),
                    original,
                    "{args:?} overwrote usage"
                );
                assert_eq!(
                    std::fs::read_dir(&usage).unwrap().count(),
                    1,
                    "{args:?} created usage files"
                );
            } else {
                assert!(!usage.exists(), "{args:?} created a usage directory");
            }
        }
    }
}

struct ProxyProcess(std::process::Child);

impl Drop for ProxyProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn register_probe_fixture(config: &TempDir, names: &[&str]) {
    let registrations = config.path().join("anthropic");
    std::fs::create_dir_all(&registrations).unwrap();
    let accounts: Vec<_> = names
        .iter()
        .map(|name| {
            serde_json::json!({"name": name, "token": format!("test-token-{name}"), "addedAt": 0})
        })
        .collect();
    std::fs::write(
        registrations.join("accounts.json"),
        serde_json::to_vec(&serde_json::json!({"accounts": accounts})).unwrap(),
    )
    .unwrap();
}

async fn read_probe_request(stream: &mut tokio::net::TcpStream) -> (String, serde_json::Value) {
    use tokio::io::AsyncReadExt;

    let mut request = Vec::new();
    let body_offset = loop {
        let mut chunk = [0; 4096];
        let len = stream.read(&mut chunk).await.unwrap();
        assert_ne!(len, 0);
        request.extend_from_slice(&chunk[..len]);
        let Some(end) = request.windows(4).position(|part| part == b"\r\n\r\n") else {
            continue;
        };
        let headers = String::from_utf8_lossy(&request[..end]);
        let body_len = headers
            .lines()
            .find_map(|line| {
                let (key, value) = line.split_once(':')?;
                key.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().unwrap())
            })
            .unwrap();
        if request.len() >= end + 4 + body_len {
            break end + 4;
        }
    };
    (
        String::from_utf8_lossy(&request[..body_offset]).into_owned(),
        serde_json::from_slice(&request[body_offset..]).unwrap(),
    )
}

const MOCK_UPDATED_USAGE: &str = concat!(
    "HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n",
    "anthropic-ratelimit-unified-5h-utilization: 0.1\r\n",
    "anthropic-ratelimit-unified-5h-reset: 4102444800\r\n",
    "anthropic-ratelimit-unified-7d-utilization: 0.2\r\n",
    "anthropic-ratelimit-unified-7d-reset: 4102531200\r\n",
    "anthropic-ratelimit-unified-7d_oi-utilization: 0.3\r\n",
    "anthropic-ratelimit-unified-7d_oi-reset: 4102531200\r\n\r\n{}"
);

fn accounts_test_executable() -> std::ffi::OsString {
    std::env::var_os("CCP_ACCOUNTS_TEST_BIN")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_claude-code-proxy").into())
}

fn spawn_test_proxy(config: &TempDir, base_url: &str, threshold: Option<&str>) -> ProxyProcess {
    use std::process::Stdio;
    let mut command = std::process::Command::new(accounts_test_executable());
    command
        .args(["serve", "--no-monitor", "--port", "0"])
        .env("CCP_CONFIG_DIR", config.path())
        .env("XDG_STATE_HOME", config.path())
        .env("LOCALAPPDATA", config.path())
        .env("CCP_BIND_ADDRESS", "127.0.0.1")
        .env("CCP_ANTHROPIC_BASE_URL", base_url)
        .env_remove("CCP_ANTHROPIC_SWITCH_THRESHOLD")
        .env("CCP_ANTHROPIC_ACTIVE_ACCOUNT", "first")
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env("no_proxy", "127.0.0.1,localhost")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(threshold) = threshold {
        command.env("CCP_ANTHROPIC_SWITCH_THRESHOLD", threshold);
    }
    ProxyProcess(command.spawn().unwrap())
}

async fn wait_for_messages_url(config: &TempDir) -> reqwest::Url {
    use std::time::Duration;
    let port = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let log = std::fs::read_to_string(config.path().join("claude-code-proxy/proxy.log"))
                .unwrap_or_default();
            if let Some(port) = log
                .lines()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .find(|row| row["msg"] == "server listening")
                .and_then(|row| row["fields"]["port"].as_u64())
                .and_then(|port| u16::try_from(port).ok())
            {
                break port;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("test proxy should finish its synthetic startup probes");
    let mut messages_url = reqwest::Url::parse("http://127.0.0.1/v1/messages").unwrap();
    messages_url.set_port(Some(port)).unwrap();
    messages_url
}

async fn update_against_mock(
    config: &TempDir,
    responses: &[(&str, Option<&str>)],
) -> std::process::Output {
    use std::time::Duration;
    use tokio::io::AsyncWriteExt;

    let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    // The same fixture can verify an installed release CLI after installation.
    let mut command = std::process::Command::new(accounts_test_executable());
    command
        .args(["anthropic", "accounts", "update"])
        .env("CCP_CONFIG_DIR", config.path())
        .env("XDG_STATE_HOME", config.path())
        .env("LOCALAPPDATA", config.path())
        .env("CCP_ANTHROPIC_SWITCH_THRESHOLD", "98")
        .env(
            "CCP_ANTHROPIC_BASE_URL",
            format!("http://{}", upstream.local_addr().unwrap()),
        )
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env("no_proxy", "127.0.0.1,localhost")
        .env("TZ", "UTC");
    let output = tokio::task::spawn_blocking(move || command.output().unwrap());
    let mock = async {
        for (name, response) in responses {
            let (mut stream, _) = upstream.accept().await.unwrap();
            let (headers, body) = read_probe_request(&mut stream).await;
            assert!(headers.starts_with("POST /v1/messages?beta=true HTTP/1.1"));
            assert_eq!(body["max_tokens"], 1);
            assert_eq!(body["stream"], false);
            assert!(
                headers.contains(&format!("Bearer test-token-{name}\r\n")),
                "expected the next probe to use {name} in registration order"
            );
            if let Some(response) = response {
                let header_end = response.find("\r\n\r\n").unwrap() + 4;
                let (head, body) = response.as_bytes().split_at(header_end);
                stream.write_all(head).await.unwrap();
                if !body.is_empty() {
                    assert!(
                        tokio::time::timeout(Duration::from_millis(150), upstream.accept())
                            .await
                            .is_err(),
                        "another probe started before the response for {name} finished"
                    );
                    stream.write_all(body).await.unwrap();
                }
            }
        }
    };
    let (output, ()) = tokio::time::timeout(Duration::from_secs(15), async {
        tokio::join!(output, mock)
    })
    .await
    .expect("accounts update should finish all probes");
    let output = output.unwrap();
    assert!(!String::from_utf8_lossy(&output.stdout).contains("test-token-"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("test-token-"));
    output
}

#[tokio::test]
async fn update_releases_cached_blocks_in_a_running_proxy_without_restart() {
    use std::time::Duration;
    use tokio::io::AsyncWriteExt;

    const EXHAUSTED: &str = concat!(
        "HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n",
        "anthropic-ratelimit-unified-7d-utilization: 0.23\r\n",
        "anthropic-ratelimit-unified-7d_oi-utilization: 1.0\r\n",
        "anthropic-ratelimit-unified-7d_oi-reset: 4102444800\r\n\r\n{}"
    );
    const REJECTED: &str = concat!(
        "HTTP/1.1 429 Too Many Requests\r\ncontent-length: 2\r\nconnection: close\r\n",
        "anthropic-ratelimit-unified-7d-utilization: 0.23\r\n",
        "anthropic-ratelimit-unified-7d_oi-utilization: 1.0\r\n",
        "anthropic-ratelimit-unified-7d_oi-reset: 4102444800\r\n\r\n{}"
    );
    const RECOVERED: &str = concat!(
        "HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n",
        "anthropic-ratelimit-unified-7d-utilization: 0.23\r\n",
        "anthropic-ratelimit-unified-7d_oi-utilization: 0.26\r\n",
        "anthropic-ratelimit-unified-7d_oi-reset: 4102444800\r\n\r\n{}"
    );
    let config = TempDir::new().unwrap();
    register_probe_fixture(&config, &["first", "second"]);
    let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", upstream.local_addr().unwrap());
    let mock = tokio::spawn(async move {
        let mut requests = Vec::new();
        // Two startup probes and the request after recovery reach the upstream.
        for _ in 0..3 {
            let (mut stream, _) = upstream.accept().await.unwrap();
            let (headers, body) = read_probe_request(&mut stream).await;
            let response = if body["max_tokens"] == 1 {
                EXHAUSTED
            } else if headers.contains("Bearer test-token-second\r\n") {
                RECOVERED
            } else {
                REJECTED
            };
            stream.write_all(response.as_bytes()).await.unwrap();
            requests.push(headers);
        }
        requests
    });
    let _proxy = spawn_test_proxy(&config, &base_url, Some("98"));
    let messages_url = wait_for_messages_url(&config).await;
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let request = || {
        client
            .post(messages_url.clone())
            .bearer_auth("test-original-token")
            .json(
                &serde_json::json!({"model":"claude-fable-5-2","max_tokens":16,
            "messages":[{"role":"user","content":"test"}]}),
            )
    };
    let before = request().send().await.unwrap();
    assert_eq!(before.status(), 429);
    assert!(before.headers().contains_key("retry-after"));
    assert_eq!(
        before.json::<serde_json::Value>().await.unwrap()["error"]["type"],
        "rate_limit_error"
    );
    let updated = update_against_mock(
        &config,
        &[("first", Some(concat!(
            "HTTP/1.1 429 Too Many Requests\r\ncontent-length: 2\r\nconnection: close\r\nretry-after: 0\r\n",
            "anthropic-ratelimit-unified-7d-utilization: 0.23\r\n\r\n{}"
        ))), ("second", Some(RECOVERED))],
    )
    .await;
    assert!(
        updated.status.success(),
        "{}",
        String::from_utf8_lossy(&updated.stderr)
    );
    // The update must reach the idle server before sending another request.
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            let log = std::fs::read_to_string(config.path().join("claude-code-proxy/proxy.log"))
                .unwrap_or_default();
            if log
                .lines()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .any(|row| {
                    row["msg"] == "anthropic_accounts_usage_reloaded"
                        && row["fields"]["reqId"] == "usage-watcher"
                        && row["fields"]["eligibleAccountCount"] == 1
                })
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("accounts update must be applied without another client request");
    let after = request().send().await.unwrap();
    let status = after.status();
    after.bytes().await.unwrap();
    let requests = tokio::time::timeout(Duration::from_secs(5), mock)
        .await
        .unwrap()
        .unwrap();
    assert!(
        requests
            .last()
            .unwrap()
            .contains("Bearer test-token-second\r\n"),
        "the next request must use the recovered account without restarting the proxy"
    );
    assert_eq!(status, 200);
}

#[tokio::test]
async fn headerless_429_fails_over_without_stopping_other_sessions() {
    use std::time::Duration;
    use tokio::io::AsyncWriteExt;

    let names = ["a", "b", "c", "d", "e", "f", "weekly", "fable"];
    let config = TempDir::new().unwrap();
    register_probe_fixture(&config, &names);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let (sent, attempts) = std::sync::mpsc::channel();
    let mock = tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let (headers, body) = read_probe_request(&mut stream).await;
            let account = names
                .iter()
                .copied()
                .find(|name| headers.contains(&format!("Bearer test-token-{name}\r\n")))
                .expect("request uses a registered test account");
            let response = if body["max_tokens"] == 1 {
                match account {
                    "weekly" => {
                        "HTTP/1.1 200 OK\r\nanthropic-ratelimit-unified-7d-utilization: 1\r\nanthropic-ratelimit-unified-7d-reset: 4102444800\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}"
                    }
                    "fable" => {
                        "HTTP/1.1 200 OK\r\nanthropic-ratelimit-unified-7d_oi-utilization: 1\r\nanthropic-ratelimit-unified-7d_oi-reset: 4102444800\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}"
                    }
                    _ => MOCK_UPDATED_USAGE,
                }
            } else {
                sent.send(account).unwrap();
                if body["messages"][0]["content"] == "limited" {
                    "HTTP/1.1 429 Too Many Requests\r\nrequest-id: test-upstream\r\ncontent-type: application/json\r\ncontent-length: 19\r\nconnection: close\r\n\r\n{\"error\":\"limited\"}"
                } else {
                    MOCK_UPDATED_USAGE
                }
            };
            stream.write_all(response.as_bytes()).await.unwrap();
        }
    });
    let _proxy = spawn_test_proxy(&config, &base_url, Some("98"));
    let url = wait_for_messages_url(&config).await;
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let request = |model: &str, message: &str| {
        client
            .post(url.clone())
            .header("x-claude-code-session-id", uuid::Uuid::new_v4().to_string())
            .bearer_auth("test-original-token")
            .json(&serde_json::json!({
                "model": model, "max_tokens": 16, "messages": [{"role":"user","content":message}]
            }))
    };

    let rejected = request("claude-fable-5-2", "limited").send().await.unwrap();
    assert_eq!(rejected.status(), 429);
    assert_eq!(rejected.headers()["request-id"], "test-upstream");
    assert_eq!(rejected.text().await.unwrap(), r#"{"error":"limited"}"#);
    let mut tried: Vec<_> = attempts.try_iter().collect();
    let final_account = *tried.last().expect("upstream receives a named attempt");
    tried.sort_unstable();
    assert_eq!(tried, names[..6], "each eligible account is tried once");
    let snapshot: serde_json::Value = client
        .get(url.join("/monitor").unwrap())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        snapshot["snapshot"]["recent"][0]["error"],
        format!(
            "account={final_account} · Too Many Requests · upstream 429 · attempts=6 · limited · request-id test-upstream"
        )
    );

    for model in ["claude-fable-5-2", "claude-opus-5-5"] {
        let independent = request(model, "independent").send().await.unwrap();
        assert_eq!(
            independent.status(),
            200,
            "a new {model} session can connect"
        );
        let tried: Vec<_> = attempts.try_iter().collect();
        assert_eq!(tried.len(), 1);
        assert!(names[..6].contains(&tried[0]));
    }
    mock.abort();
}

#[tokio::test]
async fn monitor_reports_upstream_429_details_and_preserves_the_wire_response() {
    use std::time::Duration;
    use tokio::io::AsyncWriteExt;

    const BODY: &str = r#"{"type":"error","error":{"type":"rate_limit_error","message":"Error"},"request_id":"req_from_body"}"#;
    let config = TempDir::new().unwrap();
    register_probe_fixture(&config, &["first"]);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let mock = tokio::spawn(async move {
        let (mut probe, _) = listener.accept().await.unwrap();
        read_probe_request(&mut probe).await;
        probe
            .write_all(MOCK_UPDATED_USAGE.as_bytes())
            .await
            .unwrap();
        for headers in [
            "",
            concat!(
                "request-id: req_from_header\r\nretry-after: 60\r\n",
                "anthropic-ratelimit-unified-representative-claim: seven_day\r\n",
                "set-cookie: unrelated=test\r\n"
            ),
        ] {
            let (mut stream, _) = listener.accept().await.unwrap();
            read_probe_request(&mut stream).await;
            let response = format!(
                "HTTP/1.1 429 Too Many Requests\r\n{headers}content-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{BODY}",
                BODY.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        }
    });
    let _proxy = spawn_test_proxy(&config, &base_url, Some("98"));
    let url = wait_for_messages_url(&config).await;
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let request = || {
        client.post(url.clone()).json(&serde_json::json!({
            "model":"claude-fable-5-2","max_tokens":16,"messages":[{"role":"user","content":"test"}]
        }))
    };
    let monitor = || client.get(url.join("/monitor").unwrap()).send();

    for (expected, expected_headers) in [
        (
            "account=first · rate_limit_error · upstream 429 · attempts=1 · Error · request-id req_from_body",
            serde_json::json!({}),
        ),
        (
            "account=first · rate_limit_error · upstream 429 · attempts=1 · Error · Retry-After 60 · representative-claim seven_day · request-id req_from_header",
            serde_json::json!({"request-id":"req_from_header","retry-after":"60","anthropic-ratelimit-unified-representative-claim":"seven_day"}),
        ),
    ] {
        let response = request().send().await.unwrap();
        assert_eq!(response.status(), 429);
        if let Some(id) = expected_headers["request-id"].as_str() {
            assert_eq!(response.headers()["request-id"], id);
            assert_eq!(response.headers()["retry-after"], "60");
        }
        assert_eq!(response.text().await.unwrap(), BODY);
        let snapshot = monitor()
            .await
            .unwrap()
            .json::<serde_json::Value>()
            .await
            .unwrap();
        let row = &snapshot["snapshot"]["recent"][0];
        assert_eq!(row["error"], expected);
        let suffix = format!("-{}.json", row["request_id"].as_str().unwrap());
        let file = std::fs::read_dir(config.path().join("claude-code-proxy/errors"))
            .unwrap()
            .flatten()
            .find(|entry| entry.file_name().to_string_lossy().ends_with(&suffix))
            .unwrap();
        let capture: serde_json::Value =
            serde_json::from_slice(&std::fs::read(file.path()).unwrap()).unwrap();
        assert_eq!(capture["response"]["headers"], expected_headers);
        assert_eq!(capture["account"], "first");
        assert_eq!(capture["attemptCount"], 1);
        assert_eq!(capture["attemptedAccounts"], serde_json::json!(["first"]));
        assert_eq!(capture["response"]["json"]["request_id"], "req_from_body");
    }

    let local = request().send().await.unwrap();
    assert_eq!(local.status(), 429);
    let snapshot = monitor()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    assert!(
        snapshot["snapshot"]["recent"][0]["error"]
            .as_str()
            .unwrap()
            .starts_with("All registered Claude accounts are currently unavailable")
    );
    mock.await.unwrap();
}

#[tokio::test]
async fn running_proxy_and_list_keep_the_current_account_across_priority_changes() {
    use std::time::Duration;
    use tokio::io::AsyncWriteExt;

    let config = TempDir::new().unwrap();
    let accounts = [
        ("second", "80"),
        ("third", "0"),
        ("tied", "80"),
        ("unknown", "100"),
        ("limited", "100"),
        ("limited-oi", "100"),
        ("first", "80"),
    ];
    for (name, priority) in accounts {
        anthropic_accounts_command(&config, &["add", name, "--priority", priority])
            .unwrap()
            .write_stdin(format!("test-token-{name}\n"))
            .assert()
            .success();
    }
    let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", upstream.local_addr().unwrap());
    let mock = tokio::spawn(async move {
        let mut attempts = Vec::new();
        for _ in 0..accounts.len() + 4 {
            let (mut stream, _) = upstream.accept().await.unwrap();
            let (headers, body) = read_probe_request(&mut stream).await;
            let name = accounts
                .into_iter()
                .map(|(name, _)| name)
                .find(|name| headers.contains(&format!("Bearer test-token-{name}\r\n")))
                .unwrap();
            let message = body["messages"][0]["content"].as_str().unwrap();
            let status = if name == "first" && message == "retry" {
                "429 Too Many Requests\r\nretry-after: 0"
            } else {
                "200 OK"
            };
            let (weekly, fable) = match name {
                "first" => (Some("0.10"), Some("0.9799")),
                "tied" => (Some("0.9799"), Some("0.05")),
                "second" => (Some("0.40"), None),
                "third" => (Some("0.97999"), None),
                "limited" => (Some("0.98"), Some("0.02")),
                "limited-oi" => (Some("0.01"), Some("0.98")),
                "unknown" => (None, None),
                _ => unreachable!(),
            };
            let mut usage = String::new();
            for (window, value) in [("7d", weekly), ("7d_oi", fable)] {
                if let Some(value) = value {
                    usage.push_str(&format!(
                        "anthropic-ratelimit-unified-{window}-utilization: {value}\r\nanthropic-ratelimit-unified-{window}-reset: 4102444800\r\n"
                    ));
                }
            }
            if body["max_tokens"] != 1 {
                if message == "retry" {
                    assert!(headers.starts_with("POST /v1/messages/test?beta=true HTTP/1.1"));
                }
                attempts.push((message.to_owned(), name));
            }
            let response = format!(
                "HTTP/1.1 {status}\r\ncontent-length: 2\r\nconnection: close\r\n{usage}\r\n{{}}"
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        }
        attempts
    });
    let _proxy = spawn_test_proxy(&config, &base_url, Some("100"));
    let messages_url = wait_for_messages_url(&config).await;
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    for message in ["before", "after", "retry"] {
        if message == "after" {
            wait_for_active_account(&config, "first").await;
            anthropic_accounts_command(&config, &["set-priority", "third", "100"])
                .unwrap()
                .assert()
                .success();
        }
        let expected = if message == "before" {
            [
                "first",
                "tied",
                "second",
                "third",
                "unknown",
                "limited",
                "limited-oi",
            ]
        } else {
            [
                "first",
                "third",
                "tied",
                "second",
                "unknown",
                "limited",
                "limited-oi",
            ]
        };
        let output = list_output(&config);
        assert_eq!(listed_account_names(&output), expected, "{message}");
        assert!(listed_cell(&output, "first", "7d_oi").starts_with("97.99%"));
        assert!(listed_cell(&output, "third", "7d").starts_with("97.999%"));
        assert_eq!(listed_cell(&output, "limited", "status"), "[リセット待ち]");
        assert_eq!(
            listed_cell(&output, "limited-oi", "status"),
            "[リセット待ち]"
        );
        let mut request_url = messages_url.clone();
        if message == "retry" {
            request_url.set_path("/v1/messages/test");
            request_url.set_query(Some("beta=true"));
        }
        let response = client
            .post(request_url)
            .json(
                &serde_json::json!({"model":"claude-fable-5-2", "max_tokens":16,
                "messages":[{"role":"user","content":message}]}),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "{message}");
        response.bytes().await.unwrap();
    }
    let attempts = tokio::time::timeout(Duration::from_secs(5), mock)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        attempts,
        [
            ("before".into(), "first"),
            ("after".into(), "first"),
            ("retry".into(), "first"),
            ("retry".into(), "third"),
        ]
    );
}

async fn wait_for_active_account(config: &TempDir, name: &str) {
    use std::time::Duration;
    tokio::time::timeout(Duration::from_secs(3), async {
        while !listed_account(&list_output(config), name).contains("[稼働中]") {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn running_proxy_reloads_changed_switch_threshold_before_selection() {
    use std::time::Duration;
    use tokio::io::AsyncWriteExt;
    const FIRST: &str = concat!(
        "HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n",
        "anthropic-ratelimit-unified-7d_oi-utilization: 0.85\r\n",
        "anthropic-ratelimit-unified-7d_oi-reset: 4102444800\r\n\r\n{}"
    );
    let config = TempDir::new().unwrap();
    register_probe_fixture(&config, &["first", "second"]);
    let config_file = config.path().join("config.json");
    anthropic_accounts_command(&config, &["set-priority", "first", "100"])
        .unwrap()
        .assert()
        .success();
    std::fs::write(&config_file, r#"{"anthropic":{"switchThreshold":0.98}}"#).unwrap();
    let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", upstream.local_addr().unwrap());
    let mock = tokio::spawn(async move {
        let mut messages = Vec::new();
        for _ in 0..5 {
            let (mut stream, _) = upstream.accept().await.unwrap();
            let (headers, body) = read_probe_request(&mut stream).await;
            let response = if headers.contains("Bearer test-token-first\r\n") {
                FIRST
            } else {
                MOCK_UPDATED_USAGE
            };
            stream.write_all(response.as_bytes()).await.unwrap();
            if body["max_tokens"] != 1 {
                messages.push(headers);
            }
        }
        messages
    });
    let _proxy = spawn_test_proxy(&config, &base_url, None);
    let messages_url = wait_for_messages_url(&config).await;
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let request = || {
        client.post(messages_url.clone())
        .json(&serde_json::json!({"model":"claude-fable-5-2","max_tokens":16,"messages":[{"role":"user","content":"test"}]}))
    };
    request().send().await.unwrap().bytes().await.unwrap();
    std::fs::write(&config_file, r#"{"anthropic":{"switchThreshold":0.80}}"#).unwrap();
    assert_eq!(
        listed_account_names(&list_output(&config)),
        ["second", "first"]
    );
    request().send().await.unwrap().bytes().await.unwrap();
    wait_for_active_account(&config, "second").await;
    std::fs::write(&config_file, r#"{"anthropic":{"switchThreshold":0.98}}"#).unwrap();
    assert_eq!(
        listed_account_names(&list_output(&config)),
        ["second", "first"]
    );
    request().send().await.unwrap().bytes().await.unwrap();
    let messages = tokio::time::timeout(Duration::from_secs(5), mock)
        .await
        .unwrap()
        .unwrap();
    assert!(messages[0].contains("Bearer test-token-first\r\n"));
    assert!(
        messages[1].contains("Bearer test-token-second\r\n"),
        "the lowered threshold must apply before selecting the next account"
    );
    assert!(
        messages[2].contains("Bearer test-token-second\r\n"),
        "recovery of a higher-priority account must preserve the current account"
    );
}

#[tokio::test]
async fn update_refreshes_all_accounts_and_preserves_selection() {
    let config = TempDir::new().unwrap();
    let names = ["first", "second", "third", "fourth", "fifth", "sixth"];
    register_probe_fixture(&config, &names);
    anthropic_accounts_command(&config, &["set-priority", "fourth", "50"])
        .unwrap()
        .assert()
        .success();
    for name in names {
        write_list_usage(
            &config,
            name,
            serde_json::json!({
                "account": name, "active": name == "second", "selectionCursor": name == "second", "invalid": true,
                "windows": {"5h": {"utilization": 0.8, "resetAtUnixSecs": 1}}
            }),
        );
    }
    let registry = config.path().join("anthropic/accounts.json");
    let registrations = std::fs::read(&registry).unwrap();
    let responses: Vec<_> = names
        .iter()
        .map(|name| (*name, Some(MOCK_UPDATED_USAGE)))
        .collect();
    let output = update_against_mock(&config, &responses).await;
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(stdout.lines().count(), names.len() + 1);
    assert_eq!(
        stdout
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .collect::<Vec<_>>(),
        [
            "name",
            "status",
            "priority",
            "available_at",
            "7d",
            "7d_oi",
            "added_at"
        ]
    );
    assert_eq!(
        listed_account_names(&stdout),
        ["second", "fourth", "fifth", "sixth", "first", "third"]
    );
    assert!(listed_account(&stdout, "second").contains("[稼働中]"));
    assert_eq!(
        listed_cell(&stdout, "second", "7d"),
        "20.0% (reset 2100/01/02 00:00)"
    );
    assert_eq!(std::fs::read(registry).unwrap(), registrations);
    for name in names {
        let snapshot: serde_json::Value = serde_json::from_slice(
            &std::fs::read(list_usage_directory(&config).join(format!("{name}.json"))).unwrap(),
        )
        .unwrap();
        assert_eq!(snapshot["lastResponseStatus"], 200);
        assert_eq!(snapshot["active"], name == "second");
        assert_eq!(snapshot["selectionCursor"], name == "second");
        assert_eq!(snapshot["eligible"], true);
        assert_eq!(snapshot["invalid"], false);
        assert!(snapshot["windows"].get("5h").is_none());
        assert_eq!(snapshot["windows"]["7d"]["utilization"], 0.2);
        assert_eq!(snapshot["windows"]["7d_oi"]["utilization"], 0.3);
    }
}

#[tokio::test]
async fn update_keeps_previous_usage_on_failures_and_replaces_windows_on_success() {
    let config = TempDir::new().unwrap();
    let names = [
        "current",
        "limited",
        "invalid",
        "offline",
        "missing",
        "unavailable",
    ];
    register_probe_fixture(&config, &names);
    for name in names {
        write_list_usage(
            &config,
            name,
            serde_json::json!({
                "account": name, "active": name == "current",
                "windows": {
                    "5h": {"utilization": 0.8, "observedAtUnixSecs": 42, "resetAtUnixSecs": 1},
                    "7d": {"utilization": 1.0, "observedAtUnixSecs": 42, "resetAtUnixSecs": 4102531200_u64},
                    "7d_oi": {"utilization": 0.3, "observedAtUnixSecs": 42, "resetAtUnixSecs": 1}
                }
            }),
        );
    }
    let previous: Vec<_> = ["offline", "missing", "unavailable"]
        .iter()
        .map(|name| {
            let path = list_usage_directory(&config).join(format!("{name}.json"));
            let bytes = std::fs::read(&path).unwrap();
            (path, bytes)
        })
        .collect();
    let output = update_against_mock(
        &config,
        &[
            (
                "current",
                Some(concat!(
                    "HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n",
                    "anthropic-ratelimit-unified-7d_oi-utilization: 0.1\r\n",
                    "anthropic-ratelimit-unified-7d_oi-reset: 4102444800\r\n\r\n{}"
                )),
            ),
            (
                "limited",
                Some(concat!(
                    "HTTP/1.1 429 Too Many Requests\r\ncontent-length: 2\r\nconnection: close\r\n",
                    "anthropic-ratelimit-unified-7d_oi-utilization: 1.0\r\n",
                    "anthropic-ratelimit-unified-7d_oi-reset: 4102444800\r\n\r\n{}"
                )),
            ),
            (
                "invalid",
                Some(
                    "HTTP/1.1 401 Unauthorized\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}",
                ),
            ),
            ("offline", None),
            (
                "missing",
                Some("HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}"),
            ),
            (
                "unavailable",
                Some(
                    "HTTP/1.1 503 Unavailable\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}",
                ),
            ),
        ],
    )
    .await;
    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(stdout.lines().count(), names.len() + 1);
    assert_eq!(
        listed_account_names(&stdout),
        [
            "current",
            "limited",
            "offline",
            "missing",
            "unavailable",
            "invalid"
        ]
    );
    assert!(listed_account(&stdout, "current").contains("[稼働中]"));
    assert!(listed_account(&stdout, "invalid").contains("[認証無効]"));
    let stderr = String::from_utf8(output.stderr).unwrap();
    for name in ["invalid", "offline", "missing", "unavailable"] {
        assert!(stderr.contains(&format!("Cannot update usage for {name}:")));
    }
    for (path, bytes) in previous {
        assert_eq!(std::fs::read(path).unwrap(), bytes);
    }
    let current: serde_json::Value = serde_json::from_slice(
        &std::fs::read(list_usage_directory(&config).join("current.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(current["active"], true);
    assert_eq!(current["eligible"], true);
    assert!(current["windows"].get("5h").is_none());
    assert!(current["windows"]["7d"].is_null());
    assert_eq!(current["windows"]["7d_oi"]["utilization"], 0.1);
    let limited: serde_json::Value = serde_json::from_slice(
        &std::fs::read(list_usage_directory(&config).join("limited.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(limited["lastResponseStatus"], 429);
    assert_eq!(limited["eligible"], false);
}

#[tokio::test]
async fn update_drops_five_hour_usage_and_does_not_restore_absent_weekly_windows() {
    let config = TempDir::new().unwrap();
    let names = ["weekly_only", "without_fable", "without_five_hour"];
    register_probe_fixture(&config, &names);
    for name in names {
        write_list_usage(
            &config,
            name,
            serde_json::json!({
                "account": name, "active": name == "weekly_only", "eligible": false,
                "blockedUntilUnixSecs": 4102444800_u64,
                "windows": {
                    "5h": {"utilization": 1.0, "observedAtUnixSecs": 42, "resetAtUnixSecs": 4102444800_u64},
                    "7d": {"utilization": 1.0, "observedAtUnixSecs": 42, "resetAtUnixSecs": 4102444800_u64},
                    "7d_oi": {"utilization": 1.0, "observedAtUnixSecs": 42, "resetAtUnixSecs": 4102444800_u64}
                }
            }),
        );
    }
    let refresh_dir = list_usage_directory(&config).join(".refresh/accounts");
    std::fs::create_dir_all(&refresh_dir).unwrap();
    for name in names {
        std::fs::copy(
            list_usage_directory(&config).join(format!("{name}.json")),
            refresh_dir.join(format!("{name}.json")),
        )
        .unwrap();
    }
    let output = update_against_mock(
        &config,
        &[
            (
                "weekly_only",
                Some(concat!(
                    "HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n",
                    "anthropic-ratelimit-unified-7d-utilization: 0.2\r\n",
                    "anthropic-ratelimit-unified-7d-reset: 4102531200\r\n\r\n{}"
                )),
            ),
            (
                "without_fable",
                Some(concat!(
                    "HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n",
                    "anthropic-ratelimit-unified-5h-utilization: 0.1\r\n",
                    "anthropic-ratelimit-unified-5h-reset: 4102444800\r\n",
                    "anthropic-ratelimit-unified-7d-utilization: 0.2\r\n",
                    "anthropic-ratelimit-unified-7d-reset: 4102531200\r\n\r\n{}"
                )),
            ),
            (
                "without_five_hour",
                Some(concat!(
                    "HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n",
                    "anthropic-ratelimit-unified-7d-utilization: 0.2\r\n",
                    "anthropic-ratelimit-unified-7d-reset: 4102531200\r\n",
                    "anthropic-ratelimit-unified-7d_oi-utilization: 0.3\r\n",
                    "anthropic-ratelimit-unified-7d_oi-reset: 4102531200\r\n\r\n{}"
                )),
            ),
        ],
    )
    .await;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(stdout.lines().count(), names.len() + 1);
    assert_eq!(
        listed_account_names(&stdout),
        ["weekly_only", "without_five_hour", "without_fable"]
    );
    assert_eq!(listed_cell(&stdout, "weekly_only", "status"), "[稼働中]");
    for (name, fable) in [
        ("weekly_only", None),
        ("without_fable", None),
        ("without_five_hour", Some(0.3)),
    ] {
        let snapshot: serde_json::Value = serde_json::from_slice(
            &std::fs::read(list_usage_directory(&config).join(format!("{name}.json"))).unwrap(),
        )
        .unwrap();
        let published: serde_json::Value = serde_json::from_slice(
            &std::fs::read(refresh_dir.join(format!("{name}.json"))).unwrap(),
        )
        .unwrap();
        assert!(published["windows"].get("5h").is_none());
        assert!(published["windowUpdatedAtUnixMicros"].get("5h").is_none());
        assert_eq!(snapshot["eligible"], true);
        assert!(snapshot["blockedUntilUnixSecs"].is_null());
        assert!(snapshot["windows"].get("5h").is_none());
        assert!(snapshot["windowUpdatedAtUnixMicros"].get("5h").is_none());
        assert_eq!(snapshot["windows"]["7d"]["utilization"], 0.2);
        assert_eq!(snapshot["windows"]["7d_oi"]["utilization"].as_f64(), fable);
        assert_eq!(listed_cell(&stdout, name, "available_at"), "今すぐ");
        if fable.is_none() {
            assert!(snapshot["windows"]["7d_oi"].is_null());
            assert_eq!(listed_cell(&stdout, name, "7d_oi"), "-- (reset --)");
        }
    }
}

#[tokio::test]
async fn update_partial_rate_limit_keeps_exhausted_fable_despite_low_weekly_usage() {
    let config = TempDir::new().unwrap();
    let name = "limited-fable";
    register_probe_fixture(&config, &[name]);
    write_list_usage(
        &config,
        name,
        serde_json::json!({
            "account":name,"eligible":false,"blockedUntilUnixSecs":4102444800_u64,
            "windows":{"7d_oi":{"utilization":1.0,"observedAtUnixSecs":42,"resetAtUnixSecs":4102444800_u64}}
        }),
    );
    let output=update_against_mock(&config,&[(name,Some(concat!(
        "HTTP/1.1 429 Too Many Requests\r\ncontent-length: 2\r\nconnection: close\r\nretry-after: 0\r\n",
        "anthropic-ratelimit-unified-7d-utilization: 0.1\r\n",
        "anthropic-ratelimit-unified-7d-reset: 4102531200\r\n\r\n{}"
    )))]).await;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let snapshot: serde_json::Value = serde_json::from_slice(
        &std::fs::read(list_usage_directory(&config).join(format!("{name}.json"))).unwrap(),
    )
    .unwrap();
    assert_eq!(snapshot["windows"]["7d"]["utilization"], 0.1);
    assert_eq!(snapshot["windows"]["7d_oi"]["utilization"], 1.0);
    assert_eq!(snapshot["windows"]["7d_oi"]["observedAtUnixSecs"], 42);
    assert_eq!(snapshot["eligible"], false);
    assert_eq!(snapshot["blockedUntilUnixSecs"], 4102444800_u64);
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(listed_account(&stdout, name).contains("[リセット待ち]"));
    assert_eq!(
        listed_cell(&stdout, name, "available_at"),
        "2100/01/01 00:00"
    );
}

#[tokio::test]
async fn update_reports_usage_write_failures() {
    let config = TempDir::new().unwrap();
    register_probe_fixture(&config, &["first"]);
    let snapshot_path = list_usage_directory(&config).join("first.json");
    std::fs::create_dir_all(&snapshot_path).unwrap();
    let output = update_against_mock(&config, &[("first", Some(MOCK_UPDATED_USAGE))]).await;
    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(stdout.lines().count(), 2);
    assert_eq!(listed_account_names(&stdout), ["first"]);
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("Cannot save usage for first:")
    );
    assert!(snapshot_path.is_dir());
}

#[tokio::test]
async fn update_reports_failure_to_publish_to_running_proxies() {
    let config = TempDir::new().unwrap();
    register_probe_fixture(&config, &["first"]);
    let usage = list_usage_directory(&config);
    std::fs::create_dir_all(&usage).unwrap();
    std::fs::write(usage.join(".refresh"), "not a directory").unwrap();
    let output = update_against_mock(&config, &[("first", Some(MOCK_UPDATED_USAGE))]).await;
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("Cannot publish usage updates"));
}

#[tokio::test]
async fn serve_refreshes_all_six_accounts_before_any_client_request() {
    use std::process::Stdio;
    use std::time::Duration;
    use tokio::io::AsyncWriteExt;

    let config = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let names = ["first", "second", "third", "forth", "five", "six"];
    register_probe_fixture(&config, &names);
    let usage = state.path().join("claude-code-proxy/anthropic/accounts");
    std::fs::create_dir_all(&usage).unwrap();
    std::fs::write(
        usage.join("first.json"),
        r#"{"account":"first","lastResponseStatus":429,"windows":{"5h":null}}"#,
    )
    .unwrap();

    let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let _child = ProxyProcess(
        std::process::Command::new(accounts_test_executable())
            .args(["serve", "--no-monitor", "--port", "0"])
            .env("CCP_CONFIG_DIR", config.path())
            .env("XDG_STATE_HOME", state.path())
            .env("LOCALAPPDATA", state.path())
            .env("CCP_BIND_ADDRESS", "127.0.0.1")
            .env("CCP_ANTHROPIC_ACTIVE_ACCOUNT", "third")
            .env(
                "CCP_ANTHROPIC_BASE_URL",
                format!("http://{}", upstream.local_addr().unwrap()),
            )
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env("no_proxy", "127.0.0.1,localhost")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );

    tokio::time::timeout(Duration::from_secs(10), async {
        let mut checked = std::collections::HashSet::new();
        for _ in names {
            let (mut stream, _) = upstream.accept().await.unwrap();
            let (headers, body) = read_probe_request(&mut stream).await;
            assert!(headers.starts_with("POST /v1/messages?beta=true HTTP/1.1"));
            let account = names
                .iter()
                .find(|name| headers.contains(&format!("Bearer test-token-{name}\r\n")))
                .unwrap();
            assert!(checked.insert(*account), "account probed more than once");
            assert_eq!(body["max_tokens"], 1);
            assert_eq!(body["stream"], false);

            stream
                .write_all(MOCK_UPDATED_USAGE.as_bytes())
                .await
                .unwrap();
        }
        loop {
            let ready = names.iter().all(|name| {
                std::fs::read(usage.join(format!("{name}.json")))
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
                    .is_some_and(|snapshot| snapshot["lastResponseStatus"] == 200)
            });
            if ready {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("serve should refresh all accounts without client traffic");

    let output = anthropic_accounts_command(&config, &["list"])
        .unwrap()
        .env("XDG_STATE_HOME", state.path())
        .env("LOCALAPPDATA", state.path())
        .env_remove("CCP_ANTHROPIC_ACTIVE_ACCOUNT")
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(
        listed_account_names(&stdout),
        ["third", "forth", "five", "six", "first", "second"]
    );

    for name in names {
        let text = std::fs::read_to_string(usage.join(format!("{name}.json"))).unwrap();
        let snapshot: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(snapshot["account"], name);
        assert!(snapshot["windows"].get("5h").is_none());
        assert!(snapshot["windowUpdatedAtUnixMicros"].get("5h").is_none());
        assert_eq!(snapshot["windows"]["7d"]["utilization"], 0.2);
        assert_eq!(snapshot["windows"]["7d_oi"]["utilization"], 0.3);
        assert_eq!(snapshot["eligible"], true);
        assert!(!text.contains("test-token-"));
    }
}
