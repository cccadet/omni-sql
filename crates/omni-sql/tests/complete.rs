use omni_core::*;
use omni_sql::{complete, Catalog, ItemKind};

fn col(name: &str, ty: &str) -> ColumnMeta {
    ColumnMeta { name: name.into(), data_type: ty.into(), nullable: true, is_primary_key: false, default_value: None, description: None, foreign_key_to: None, fields: vec![] }
}

fn pk(name: &str) -> ColumnMeta {
    ColumnMeta { is_primary_key: true, nullable: false, ..col(name, "integer") }
}

fn fk(name: &str, table: &str, column: &str) -> ColumnMeta {
    ColumnMeta { foreign_key_to: Some(ColumnRef { schema: "public".into(), table: table.into(), column: column.into() }), ..col(name, "integer") }
}

fn table(name: &str, columns: Vec<ColumnMeta>) -> RelationMeta {
    RelationMeta { name: name.into(), kind: RelationKind::Table, description: None, columns, constraints: vec![] }
}

fn catalog() -> Catalog {
    Catalog::new(
        vec![
            SchemaMeta {
                name: "public".into(),
                relations: vec![
                    table("users", vec![pk("id"), col("name", "text"), col("email", "text"), col("created_at", "timestamp")]),
                    table("orders", vec![pk("id"), fk("user_id", "users", "id"), col("total", "numeric(10,2)"), col("created_at", "timestamp")]),
                    table("Mixed", vec![col("Value", "text")]),
                ],
                functions: vec![FunctionMeta { name: "my_func".into(), signature: "a int".into(), return_type: Some("int".into()), kind: FunctionKind::Function }],
            },
            SchemaMeta { name: "sales".into(), relations: vec![table("orders", vec![col("sku", "text")])], functions: vec![] },
        ],
        vec!["public".into()],
    )
}

/// `|` marks the cursor.
fn labels(sql_with_cursor: &str) -> Vec<String> {
    run(sql_with_cursor).items.into_iter().map(|i| i.label).collect()
}

fn run(sql_with_cursor: &str) -> omni_sql::Completion {
    let cursor = sql_with_cursor.find('|').unwrap();
    let sql = sql_with_cursor.replace('|', "");
    complete(&sql, cursor, Dialect::Postgres, &catalog())
}

fn inserts(sql_with_cursor: &str) -> Vec<String> {
    run(sql_with_cursor).items.into_iter().map(|i| i.insert).collect()
}

#[test]
fn empty_editor_offers_select() {
    assert_eq!(labels("|"), vec!["SELECT * FROM"]);
    assert_eq!(labels("sel|"), vec!["SELECT * FROM"]);
}

#[test]
fn from_lists_schemas_and_relations() {
    let l = labels("SELECT * FROM |");
    assert!(l.contains(&"public".to_string()) && l.contains(&"users".to_string()) && l.contains(&"sales".to_string()));
    let l = labels("SELECT * FROM sales.|");
    assert_eq!(l, vec!["orders"]);
    let l = labels("SELECT * FROM us|");
    assert_eq!(l, vec!["users"]);
    // Same name in two schemas: the one outside the search path is qualified.
    let ins = inserts("SELECT * FROM ord|");
    assert!(ins.contains(&"orders".to_string()) && ins.contains(&"sales.orders".to_string()));
    assert!(inserts("SELECT * FROM Mix|").contains(&"\"Mixed\"".to_string()));
}

#[test]
fn columns_in_scope_after_from_is_typed_later() {
    let l = labels("SELECT | FROM users u");
    assert!(l.starts_with(&["created_at".to_string()]) || l.contains(&"email".to_string()));
    assert!(l.contains(&"All columns".to_string()));
    let l = labels("SELECT u.| FROM users u");
    assert_eq!(l, vec!["created_at", "email", "id", "name"]);
    let l = labels("SELECT u.em| FROM users u");
    assert_eq!(l, vec!["email"]);
}

#[test]
fn ambiguous_columns_are_qualified_and_selected_ones_hidden() {
    let ins = inserts("SELECT name, | FROM users u JOIN orders o ON o.user_id = u.id");
    assert!(ins.contains(&"u.id".to_string()) && ins.contains(&"o.id".to_string()));
    assert!(!ins.contains(&"name".to_string()), "already selected");
    assert!(ins.contains(&"total".to_string()));
}

#[test]
fn join_flow() {
    assert_eq!(labels("SELECT * FROM users u LEFT |"), vec!["JOIN"]);
    assert_eq!(labels("SELECT * FROM users u JOIN orders o |"), vec!["ON", "USING"]);
    assert!(labels("SELECT * FROM users u CROSS JOIN orders o |").iter().all(|l| l != "ON"));
    let fk = run("SELECT * FROM users u JOIN orders o ON |");
    assert_eq!(fk.items[0].label, "o.user_id = u.id");
    assert_eq!(fk.items[0].kind, ItemKind::JoinCondition);
    assert_eq!(labels("SELECT * FROM users u JOIN orders o USING (|"), vec!["created_at", "id"]);
    let t = labels("SELECT * FROM users u |");
    assert_eq!(t, vec!["WHERE", "JOIN", "GROUP BY", "ORDER BY", "HAVING"]);
}

#[test]
fn order_and_group_ask_for_by_then_columns() {
    assert_eq!(labels("SELECT * FROM users ORDER |"), vec!["BY"]);
    assert!(labels("SELECT * FROM users ORDER BY |").contains(&"email".to_string()));
    assert!(labels("SELECT * FROM users WHERE |").contains(&"email".to_string()));
}

#[test]
fn columns_match_inside_names() {
    let l = labels("SELECT * FROM users WHERE at|");
    assert_eq!(l.first().map(String::as_str), Some("created_at"));
}

#[test]
fn cte_columns_are_resolved_with_types_and_do_not_leak() {
    let sql = "WITH recent AS (SELECT o.id, o.total AS amount, u.* FROM orders o JOIN users u ON u.id = o.user_id) SELECT | FROM recent";
    let res = run(sql);
    let total = res.items.iter().find(|i| i.label == "amount").expect("aliased CTE column");
    assert_eq!(total.detail.as_deref(), Some("recent.amount (numeric(10,2))"));
    assert_eq!(total.tag.as_deref(), Some("CTE recent"));
    assert!(res.items.iter().any(|i| i.label == "email"), "u.* expands inside the CTE");
    assert!(!res.items.iter().any(|i| i.label == "user_id"), "inner tables do not leak");
    assert!(labels("WITH x AS (SELECT 1 AS a) SELECT * FROM |").contains(&"x".to_string()));
    assert_eq!(labels("WITH x(a, b) AS (SELECT id, name FROM users) SELECT x.| FROM x"), vec!["a", "b"]);
}

#[test]
fn derived_tables_and_correlated_subqueries() {
    assert_eq!(labels("SELECT d.| FROM (SELECT id, name AS n FROM users) d"), vec!["id", "n"]);
    let l = labels("SELECT * FROM users u WHERE EXISTS (SELECT 1 FROM orders o WHERE o.user_id = u.|)");
    assert_eq!(l, vec!["created_at", "email", "id", "name"]);
    let l = labels("SELECT * FROM users u WHERE EXISTS (SELECT 1 FROM orders o WHERE |)");
    assert!(l.contains(&"total".to_string()) && l.contains(&"email".to_string()));
}

#[test]
fn functions_need_a_prefix() {
    let l = labels("SELECT my|");
    assert!(l.contains(&"my_func".to_string()));
    assert_eq!(labels("SELECT |"), vec!["*"]);
}

#[test]
fn functions_complete_after_their_schema() {
    assert_eq!(labels("SELECT public.my|(1)"), vec!["my_func"]);
    assert_eq!(labels("SELECT public.|"), vec!["my_func"]);
    assert_eq!(labels("SELECT sales.my|"), Vec::<String>::new());
    // SQL Server cannot call a scalar function without its schema.
    let c = complete("SELECT my", 9, Dialect::SqlServer, &catalog());
    assert!(c.items.iter().any(|i| i.insert == "public.my_func"), "{:?}", c.items);
}

#[test]
fn oracle_cte_columns_are_not_quoted() {
    let catalog = Catalog::new(
        vec![SchemaMeta { name: "APP".into(), relations: vec![table("ORDERS", vec![pk("ID"), col("Odd Name", "varchar2")])], functions: vec![] }],
        vec!["APP".into()],
    );
    let inserts = |sql: &str| -> Vec<String> {
        let cursor = sql.find('|').unwrap();
        complete(&sql.replace('|', ""), cursor, Dialect::Oracle, &catalog).items.into_iter().map(|i| i.insert).collect()
    };
    assert_eq!(inserts("WITH t AS (SELECT o.id, count(*) AS n, 1 AS \"mixEd\" FROM orders o GROUP BY o.id) SELECT x.| FROM t x"), ["ID", "\"mixEd\"", "N"]);
    assert_eq!(inserts("WITH t (a, \"b\") AS (SELECT 1, 2 FROM dual) SELECT x.| FROM t x"), ["A", "\"b\""]);
    // Names from the catalog keep the quotes they need.
    assert_eq!(inserts("SELECT x.| FROM (SELECT * FROM orders) x"), ["ID", "\"Odd Name\""]);
}

#[test]
fn dialect_functions_complete() {
    assert!(labels("SELECT date_tr| FROM orders").contains(&"DATE_TRUNC".to_string()));
    let mssql = complete("SELECT datep", 12, Dialect::SqlServer, &catalog());
    assert!(mssql.items.iter().any(|i| i.label == "DATEPART"));
    assert!(!labels("SELECT datep|").contains(&"DATEPART".to_string()));
}

#[test]
fn strings_and_comments_offer_nothing() {
    for sql in ["SELECT * FROM users WHERE name = 'na|'", "SELECT * FROM users WHERE name = 'na|", "SELECT * FROM users -- na|", "SELECT /* na| */ id FROM users"] {
        assert_eq!(labels(sql), Vec::<String>::new(), "{sql}");
    }
    assert!(!labels("SELECT * FROM users WHERE name = 'it''s' AND |").is_empty());
    assert!(!labels("/* note */|").is_empty());
}

#[test]
fn insert_lists_the_columns_left() {
    assert_eq!(labels("INSERT INTO users (|) VALUES (1)"), ["id", "name", "email", "created_at"]);
    assert_eq!(labels("INSERT INTO public.users (id, email, |"), ["name", "created_at"]);
    assert_eq!(labels("INSERT INTO users (id, em|)"), ["email"]);
    assert_eq!(inserts("INSERT INTO \"Mixed\" (|)"), ["\"Value\""]);
    assert!(!labels("INSERT INTO users (id) SELECT | FROM orders").contains(&"email".to_string()));
}

#[test]
fn statement_boundaries_isolate_scope() {
    let l = labels("SELECT * FROM orders;\nSELECT u.| FROM users u");
    assert_eq!(l, vec!["created_at", "email", "id", "name"]);
}

#[test]
fn replace_range_covers_the_partial_word() {
    let r = run("SELECT * FROM us|");
    assert_eq!(r.replace, 14..16);
}

#[test]
fn column_under_the_cursor_resolves_through_aliases() {
    let at = |s: &str| {
        let cursor = s.find('|').unwrap();
        omni_sql::column_at(&s.replace('|', ""), cursor, Dialect::Postgres, &catalog()).map(|c| c.data_type)
    };
    assert_eq!(at("SELECT o.tot|al FROM orders o").as_deref(), Some("numeric(10,2)"));
    assert_eq!(at("SELECT em|ail FROM users u JOIN orders o ON o.user_id = u.id").as_deref(), Some("text"));
    assert_eq!(at("SELECT u.created_at, o.created|_at FROM users u, orders o").as_deref(), Some("timestamp"));
    assert_eq!(at("SELECT nope| FROM users"), None);
    assert_eq!(at("SELECT * FROM us|ers"), None);
}
