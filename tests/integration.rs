use ch_smart_proxy::rewrite::ForeignKeyMap;
use ch_smart_proxy::rewrite::maybe_rewrite;
use ch_smart_proxy::rewrite::rules::{MetabaseDimHydrateRule, MetabaseDimSearchRule};
use figment::{
    Figment,
    providers::{Format, Yaml},
};
use rstest::rstest;
use serde::Deserialize;
use sqlparser::{dialect::ClickHouseDialect, parser::Parser};
use std::collections::HashMap;
use std::path::PathBuf;

fn normalize_sql(sql: &str) -> String {
    Parser::parse_sql(&ClickHouseDialect {}, sql)
        .unwrap_or_else(|e| panic!("failed to parse SQL: {e}\n---\n{sql}"))
        .into_iter()
        .map(|s| s.to_string())
        .collect::<Vec<_>>()
        .join("; ")
}

#[derive(Debug, Default, Deserialize)]
struct TestConfig {
    #[serde(default)]
    foreign_keys: HashMap<String, String>,
}

fn load_fk_map() -> ForeignKeyMap {
    let config: TestConfig = Figment::new()
        .merge(Yaml::file("tests/config.yaml"))
        .extract()
        .expect("failed to load tests/config.yaml");
    ForeignKeyMap::from_raw(config.foreign_keys)
}

#[rstest]
fn execute_rule(#[files("tests/sql/rules/*/*.input.sql")] input_path: PathBuf) {
    let input_file_name =
        input_path.file_name().expect("cannot extract input file name").to_string_lossy();

    let query_name = input_file_name.split(".").next().expect("cannot extract input query name");

    let output_path = input_path.clone().with_file_name(format!("{query_name}.output.sql"));

    let input = std::fs::read_to_string(&input_path).expect("failed to read input file");
    let expected = std::fs::read_to_string(&output_path).expect("failed to read output file");

    let fk_map = load_fk_map();
    let rules: Vec<Box<dyn ch_smart_proxy::rewrite::RewriteRule>> = vec![
        Box::new(MetabaseDimHydrateRule::new()),
        Box::new(MetabaseDimSearchRule::new_with_fk_map(fk_map)),
    ];

    let (result, _) = maybe_rewrite(&input, &rules);

    assert_eq!(
        normalize_sql(&result),
        normalize_sql(&expected),
        "rewrite of {query_name} does not match expected output"
    );
}
