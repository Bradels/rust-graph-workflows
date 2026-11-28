//! Templates in configs: `{{ inputs.text }}`, `{{ steps.write.text }}`, `{{ vars.house_style }}`.
//!
//! A string that is exactly one `{{ expression }}` keeps the expression's type (a number stays
//! a number); any other string is rendered as text.

use anyhow::{Result, anyhow};
use minijinja::value::Serde;
use minijinja::{Environment, UndefinedBehavior, Value as JValue};
use serde_json::Value;

pub struct Templates {
    env: Environment<'static>,
}

impl Templates {
    pub fn new() -> Self {
        let mut env = Environment::new();
        env.set_undefined_behavior(UndefinedBehavior::Chainable);
        // Prompts are plain text, not HTML.
        env.set_auto_escape_callback(|_| minijinja::AutoEscape::None);
        env.add_filter("tojson_pretty", |v: JValue| -> String {
            serde_json::to_string_pretty(&v).unwrap_or_default()
        });
        // Text holding JSON (a script's output, a file) as a value.
        env.add_filter("fromjson", |s: String| -> Result<JValue, minijinja::Error> {
            let v: Value = serde_json::from_str(&s)
                .map_err(|e| minijinja::Error::new(minijinja::ErrorKind::InvalidOperation, format!("fromjson: {e}")))?;
            Ok(JValue::from(Serde(v)))
        });
        Templates { env }
    }

    pub fn render(&self, template: &str, ctx: &Value) -> Result<String> {
        if !template.contains("{{") && !template.contains("{%") {
            return Ok(template.to_string());
        }
        self.env
            .render_str(template, JValue::from(Serde(ctx)))
            .map_err(|e| anyhow!("template error in {:?}: {}", short(template), e))
    }

    pub fn eval(&self, expr: &str, ctx: &Value) -> Result<Value> {
        let e = self
            .env
            .compile_expression(expr)
            .map_err(|e| anyhow!("bad expression {:?}: {}", expr, e))?;
        let v = e
            .eval(JValue::from(Serde(ctx)))
            .map_err(|e| anyhow!("expression {:?} failed: {}", expr, e))?;
        if v.is_undefined() {
            return Ok(Value::Null);
        }
        Ok(serde_json::to_value(&v)?)
    }

    pub fn truthy(&self, expr: &str, ctx: &Value) -> Result<bool> {
        let e = self
            .env
            .compile_expression(expr)
            .map_err(|e| anyhow!("bad expression {:?}: {}", expr, e))?;
        let v = e
            .eval(JValue::from(Serde(ctx)))
            .map_err(|e| anyhow!("expression {:?} failed: {}", expr, e))?;
        Ok(v.is_true())
    }

    /// Render every string inside a JSON value.
    pub fn render_value(&self, v: &Value, ctx: &Value) -> Result<Value> {
        Ok(match v {
            Value::String(s) => {
                let t = s.trim();
                if let Some(inner) = t.strip_prefix("{{").and_then(|r| r.strip_suffix("}}")) {
                    if !inner.contains("{{") && !inner.contains("}}") {
                        return self.eval(inner.trim(), ctx);
                    }
                }
                Value::String(self.render(s, ctx)?)
            }
            Value::Array(a) => Value::Array(a.iter().map(|x| self.render_value(x, ctx)).collect::<Result<_>>()?),
            Value::Object(o) => {
                let mut m = serde_json::Map::new();
                for (k, x) in o {
                    m.insert(k.clone(), self.render_value(x, ctx)?);
                }
                Value::Object(m)
            }
            _ => v.clone(),
        })
    }
}

fn short(s: &str) -> String {
    let s: String = s.chars().take(60).collect();
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn whole_expressions_keep_their_type() {
        let t = Templates::new();
        let ctx = json!({"inputs": {"n": 4, "s": "a"}, "steps": {}});
        assert_eq!(t.render_value(&json!("{{ inputs.n * 2 }}"), &ctx).unwrap(), json!(8));
        assert_eq!(t.render_value(&json!("x{{ inputs.n }}"), &ctx).unwrap(), json!("x4"));
        assert_eq!(t.render_value(&json!("{{ steps.missing.text }}"), &ctx).unwrap(), json!(null));
        assert!(!t.truthy("steps.review.decision == 'retry'", &ctx).unwrap());
    }
}
