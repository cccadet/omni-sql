//! Execution plans as text for the Plan view. SQL Server's arrive as one
//! line of XML: shown as its operators, indented under the one they feed.

use omni_core::{Plan, PlanFormat};

pub fn text(plan: Plan) -> String {
    match plan.format {
        PlanFormat::Xml => showplan(&plan.text).unwrap_or_else(|| plan.text.replace("><", ">\n<")),
        _ => plan.text,
    }
}

/// The value of `name` in a start tag, with the XML entities decoded.
fn attribute(tag: &str, name: &str) -> Option<String> {
    let start = tag.find(&format!(" {name}=\""))? + name.len() + 3;
    let value = &tag[start..start + tag[start..].find('"')?];
    Some(value.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&amp;", "&"))
}

/// `None` when the XML has no operators.
fn showplan(xml: &str) -> Option<String> {
    let mut lines: Vec<String> = vec![];
    // The line of each open operator, and whether it names its object already.
    let mut open: Vec<(usize, bool)> = vec![];
    let mut operators = 0;
    for tag in xml.split('<').skip(1) {
        let tag = &tag[..tag.find('>').unwrap_or(tag.len())];
        if tag.starts_with("StmtSimple ") {
            if !lines.is_empty() {
                lines.push(String::new());
            }
            lines.extend(attribute(tag, "StatementText").map(|t| t.trim().to_string()));
        } else if tag.starts_with("RelOp ") {
            operators += 1;
            let physical = attribute(tag, "PhysicalOp").unwrap_or_default();
            let logical = attribute(tag, "LogicalOp").filter(|l| *l != physical).map(|l| format!(" ({l})")).unwrap_or_default();
            let value = |name: &str| attribute(tag, name).unwrap_or_else(|| "?".into());
            lines.push(format!("{}{physical}{logical}  rows={} cost={}", "  ".repeat(open.len()), value("EstimateRows"), value("EstimatedTotalSubtreeCost")));
            open.push((lines.len() - 1, false));
        } else if tag == "/RelOp" {
            open.pop();
        } else if tag.starts_with("Object ")
            && let Some((line, named @ false)) = open.last_mut()
        {
            *named = true;
            let object = ["Schema", "Table", "Index"].iter().filter_map(|n| attribute(tag, n)).collect::<Vec<_>>().join(".");
            if !object.is_empty() {
                lines[*line].push_str(&format!("  {object}"));
            }
        }
    }
    (operators > 0).then(|| lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sql_server_plans_show_their_operators() {
        let xml = r#"<ShowPlanXML><StmtSimple StatementText="SELECT * FROM a WHERE x &lt; 1"><QueryPlan><RelOp NodeId="0" PhysicalOp="Nested Loops" LogicalOp="Inner Join" EstimateRows="2" EstimatedTotalSubtreeCost="0.5"><NestedLoops><RelOp NodeId="1" PhysicalOp="Index Seek" LogicalOp="Index Seek" EstimateRows="1" EstimatedTotalSubtreeCost="0.1"><IndexScan><Object Database="[d]" Schema="[dbo]" Table="[a]" Index="[pk]"/><Object Table="[other]"/></IndexScan></RelOp></NestedLoops></RelOp></QueryPlan></StmtSimple></ShowPlanXML>"#;
        assert_eq!(
            text(Plan { format: PlanFormat::Xml, text: xml.into() }),
            "SELECT * FROM a WHERE x < 1\nNested Loops (Inner Join)  rows=2 cost=0.5\n  Index Seek  rows=1 cost=0.1  [dbo].[a].[pk]"
        );
        assert_eq!(text(Plan { format: PlanFormat::Xml, text: "<a><b/></a>".into() }), "<a>\n<b/>\n</a>");
    }
}
