// Same cases as services/jvm-sidecar ScopeResolverTest / QueryEditabilityAnalyzerTest.
use polyglot_sql::DialectType::{self, Generic};
use spike_polyglot::*;

fn cols(sql: &str) -> Vec<(String, Vec<String>)> {
    resolve_ctes(sql, Generic).into_iter().map(|c| (c.name, c.columns)).collect()
}
fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

#[test]
fn cte_reported_bug_with_invalid_outer_select() {
    let sql = r#"with b1 as (
SELECT g.idguia,
       g.DTSOLICITACAO,
       SUM(CASE
           WHEN gi.CDGUIAITEMSTATUS in ('APRO','EXEC') THEN gi.NRQTDITEMAUTORIZADO
           WHEN gi.CDGUIAITEMSTATUS = 'PAUD' THEN gi.NRQTDITEMSOLICITADO
           ELSE 0
           END)
           AS QTD_SESSOES_TERAPIA_20D
FROM AUTORIZADOR.GUIAITEM gi
         JOIN AUTORIZADOR.GUIA g ON gi.IDGUIA = g.IDGUIA
         JOIN AUTORIZADOR.BENEFICIARIO b ON g.IDBENEFICIARIO = b.IDBENEFICIARIO
         JOIN AUTORIZADOR.PESSOA
    r ON b.IDPESSOA = r.IDPESSOA
WHERE gi.BLEXCLUSAO = 'N'
  and g.CDGUIASTATUS in ('APRO','EXEC','PAUD')
  AND gi.CDPROCEDIMENTOINSUMO IN
      ('50000470', '50005286',
       '50000616', '50005308',
       '50000080', '50005340')
  AND g.DTSOLICITACAO >= sysdate - 20
  AND g.DTSOLICITACAO <= sysdate
group by g.idguia,g.DTSOLICITACAO
order by g.idguia
)
select  from b1"#;
    for d in [Generic, DialectType::Oracle] {
        let r = resolve_ctes(sql, d);
        assert_eq!(r.len(), 1, "{d:?}");
        assert_eq!(r[0].columns, s(&["idguia", "DTSOLICITACAO", "QTD_SESSOES_TERAPIA_20D"]), "{d:?}");
    }
}

#[test]
fn cte_explicit_column_list_wins() {
    assert_eq!(cols("with b1 (a, b) as (select x, y from t) select from b1"), vec![("b1".into(), s(&["a", "b"]))]);
}

#[test]
fn cte_multiple() {
    let r = cols("with a as (select 1 as num), b as (select 2 as two, 3 as three) select from a join b on true");
    assert_eq!(r, vec![("a".into(), s(&["num"])), ("b".into(), s(&["two", "three"]))]);
}

#[test]
fn cte_union_takes_first_branch_names() {
    assert_eq!(cols("with u as (select id, name from t1 union select id, name from t2) select from u")[0].1, s(&["id", "name"]));
}

#[test]
fn cte_select_star_gives_up() {
    assert!(cols("with s as (select * from t) select from s").is_empty());
}

#[test]
fn cte_no_with_and_garbage() {
    assert!(cols("select * from t").is_empty());
    for g in ["with (((", "with", ""] {
        assert!(cols(g).is_empty(), "{g}");
    }
}

fn ed(sql: &str) -> QueryEditability {
    analyze_editability(sql, Generic)
}

#[test]
fn edit_select_star_single_table() {
    let r = ed("select * from users");
    assert!(r.editable && r.select_star && r.columns.is_empty());
    assert_eq!(r.table, Some(EditableTable { schema: None, name: "users".into() }));
}

#[test]
fn edit_schema_qualified() {
    assert_eq!(ed("select * from public.users").table, Some(EditableTable { schema: Some("public".into()), name: "users".into() }));
}

#[test]
fn edit_postgres_interval_predicate_without_normalization() {
    for d in [Generic, DialectType::PostgreSQL] {
        let r = analyze_editability("SELECT * FROM public.customers WHERE created_at > CURRENT_TIMESTAMP - INTERVAL '1 days';", d);
        assert!(r.editable, "{d:?}: {:?}", r.reason);
        assert_eq!(r.table, Some(EditableTable { schema: Some("public".into()), name: "customers".into() }));
    }
}

#[test]
fn edit_day_intervals_and_quoted_text() {
    for sql in [
        "SELECT id FROM users WHERE created_at > CURRENT_TIMESTAMP - interval '1.5 day' AND created_at < CURRENT_TIMESTAMP - INTERVAL '2 days' ORDER BY id;",
        "SELECT id FROM users WHERE name = 'owner''s interval text' AND created_at > CURRENT_TIMESTAMP - INTERVAL '1 days'",
    ] {
        let r = analyze_editability(sql, DialectType::PostgreSQL);
        assert!(r.editable, "{sql}: {:?}", r.reason);
        assert_eq!(r.columns, vec![Some("id".to_string())]);
    }
}

#[test]
fn edit_rejections() {
    for sql in [
        "SELECT a.id FROM users a JOIN orders b ON a.id = b.user_id WHERE b.created_at > CURRENT_TIMESTAMP - INTERVAL '1 days'",
        "SELECT id FROM users HAVING count(*) > 1",
        "SELECT row_number() OVER w FROM users WINDOW w AS (ORDER BY id)",
        "SELECT row_number() OVER (ORDER BY id) FROM users",
        "SELECT 1",
        "select * from a join b on a.id = b.a_id",
        "select * from a, b where a.id = b.a_id",
        "select * from (select * from users) t",
        "select id from a union select id from b",
        "select distinct name from users",
        "select department, count(*) from users group by department",
        "select *, 1 as extra from users",
        "update users set name = 'x'",
        "select * from (((",
        "",
        "not sql at all",
    ] {
        assert!(!ed(sql).editable, "{sql}");
    }
    assert!(ed("select * from a join b on a.id = b.a_id").reason.unwrap().contains("JOIN"));
}

#[test]
fn edit_alias_and_columns() {
    assert_eq!(ed("select * from users u").table, Some(EditableTable { schema: None, name: "users".into() }));
    let r = ed("select id, name as full_name from users");
    assert!(r.editable && !r.select_star);
    assert_eq!(r.columns, vec![Some("id".into()), Some("name".into())]);
    let r = ed("select id, price * 2 as double_price from products");
    assert!(r.editable);
    assert_eq!(r.columns, vec![Some("id".into()), None]);
}
