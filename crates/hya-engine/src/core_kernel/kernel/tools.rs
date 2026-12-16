//! Standard tool contracts and the state transition owned by the kernel.
use crate::tool::ToolError;
pub use crate::tool::standard::{
    BASH, JOB, REWRITE, SKILL, SKILL_PROMPT, TODO, action_schemas, check_action,
    check_rewrite_input, rewrite_schema, todo_schema,
};
pub use crate::tool::{RESERVED_KERNEL_TOOLS as RESERVED, is_reserved_kernel_tool as is_reserved};
use hya_domain::domain::{
    TodoItem, TodoStatus,
    tool_error::{FailureKind, ToolFailure},
};
use serde_json::Value;

const OP_HINT: &str = r#"use add, edit, status, or remove; for example {"op":"add","content":"report.json exists and validates"}"#;

pub(in crate::core_kernel::kernel) fn apply_todo(
    input: Value,
    cur: &[TodoItem],
    mut last_id: u64,
) -> Result<Vec<TodoItem>, ToolError> {
    let Value::Object(mut top) = input else {
        return Err(ToolError::Input("expected object with `ops`".into()));
    };
    if !top.contains_key("ops") {
        return Err(ToolFailure::new(
            FailureKind::Input,
            "MISSING_ARGUMENT",
            "Required argument `ops` is missing.",
        )
        .hint("Provide `ops` as an array of operations.")
        .retryable(false)
        .into());
    }
    let Some(Value::Array(ops)) = top.remove("ops").filter(|_| top.is_empty()) else {
        return Err(ToolError::Input(
            "expected object with only `ops` array".into(),
        ));
    };
    let mut items = cur.to_vec();
    let find = |xs: &[TodoItem], id: &str| {
        let bare = id.strip_prefix('#').unwrap_or(id);
        xs.iter()
            .position(|i| i.id == bare)
            .ok_or_else(|| ToolError::Input(format!("unknown todo id `{id}`")))
    };
    let nonblank = |c: String| {
        if c.trim().is_empty() {
            Err(ToolError::Input("todo content must not be blank".into()))
        } else {
            Ok(c)
        }
    };
    for raw in ops {
        let Value::Object(mut o) = raw else {
            return Err(ToolError::Input(OP_HINT.into()));
        };
        let str_opt = |m: &mut serde_json::Map<String, Value>, k| match m.remove(k) {
            None => Ok(None),
            Some(Value::String(s)) => Ok(Some(s)),
            Some(_) => Err(ToolError::Input(OP_HINT.into())),
        };
        let (op, id, content) = (
            str_opt(&mut o, "op")?,
            str_opt(&mut o, "id")?,
            str_opt(&mut o, "content")?,
        );
        let status = o
            .remove("status")
            .map(|v| {
                serde_json::from_value::<TodoStatus>(v)
                    .map_err(|e| ToolError::Input(format!("{e}; {OP_HINT}")))
            })
            .transpose()?;
        if !o.is_empty() {
            return Err(ToolError::Input(OP_HINT.into()));
        }
        match (op.as_deref(), id, content, status) {
            (Some("add"), None, Some(c), s) => {
                last_id = last_id
                    .checked_add(1)
                    .ok_or_else(|| ToolError::Input("no todo ids available".into()))?;
                items.push(TodoItem {
                    id: last_id.to_string(),
                    content: nonblank(c)?,
                    status: s.unwrap_or(TodoStatus::Pending),
                });
            }
            (Some("edit" | "status"), Some(id), c, s) => {
                if c.is_none() && s.is_none() {
                    return Err(ToolError::Input(format!(
                        "todo edit or status requires content or status; {OP_HINT}"
                    )));
                }
                let i = find(&items, &id)?;
                if let Some(c) = c {
                    items[i].content = nonblank(c)?;
                }
                if let Some(s) = s {
                    items[i].status = s;
                }
            }
            (Some("remove"), Some(id), None, None) => {
                items.remove(find(&items, &id)?);
            }
            _ => return Err(ToolError::Input(OP_HINT.into())),
        }
    }
    Ok(items)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn todo_ops_apply_and_validate() {
        let items = apply_todo(
            json!({"ops": [
                {"op": "add", "content": "tests pass", "status": "in_progress"},
                {"op": "status", "id": "#1", "status": "completed"},
                {"op": "edit", "id": "1", "content": "all tests pass"},
            ]}),
            &[],
            0,
        )
        .unwrap();
        assert_eq!(items[0].content, "all tests pass");
        assert_eq!(items[0].status, TodoStatus::Completed);
        for bad in [
            json!({"op":"done","id":"#1"}),
            json!({"op":"add","id":"1","content":"x"}),
            json!({"op":"remove","id":"#1","content":"x"}),
        ] {
            assert!(
                apply_todo(json!({"ops":[bad]}), &items, 1)
                    .unwrap_err()
                    .to_string()
                    .contains(OP_HINT)
            );
        }
        assert!(matches!(
            apply_todo(json!({"ops":[{"op":"edit","id":"1"}]}), &items, 1),
            Err(ToolError::Input(_))
        ));
    }
}
