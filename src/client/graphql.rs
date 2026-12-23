use super::GitLabClient;
use crate::models::manager::RunnerManager;
use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::Value;
use std::{collections::HashMap, fmt::Write};

const MANAGER_FIELDS: &str = "id system_id:systemId created_at:createdAt contacted_at:contactedAt ip_address:ipAddress status version revision platform:platformName architecture:architectureName";

#[derive(Deserialize)]
struct Envelope {
    data: HashMap<String, Value>,
    #[serde(default)]
    errors: Vec<GraphqlError>,
}

#[derive(Deserialize)]
struct GraphqlError {
    #[serde(default)]
    path: Vec<Value>,
}

impl GitLabClient {
    pub(crate) async fn batch_managers(
        &self,
        ids: &[u64],
    ) -> Result<HashMap<u64, Vec<RunnerManager>>> {
        let mut query = String::from("query RunnerManagers {");
        for id in ids {
            write!(query, " r{id}:runner(id:\"gid://gitlab/Ci::Runner/{id}\") {{ id managers(first:20) {{ pageInfo {{ hasNextPage }} nodes {{ {MANAGER_FIELDS} }} }} }}")?;
        }
        query.push('}');
        let response: Envelope = self
            .client
            .post(format!("{}/api/graphql", self.host.trim_end_matches('/')))
            .json(&serde_json::json!({ "query": query }))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        complete_managers(response, ids)
    }
}

fn complete_managers(
    mut response: Envelope,
    ids: &[u64],
) -> Result<HashMap<u64, Vec<RunnerManager>>> {
    for error in response.errors {
        let alias = error
            .path
            .first()
            .and_then(Value::as_str)
            .context("GraphQL batch failed")?;
        response.data.remove(alias);
    }
    Ok(ids
        .iter()
        .filter_map(|&id| {
            let runner = response.data.remove(&format!("r{id}"))?;
            if runner.get("id")?.as_str()? != format!("gid://gitlab/Ci::Runner/{id}")
                || runner
                    .pointer("/managers/pageInfo/hasNextPage")?
                    .as_bool()?
            {
                return None;
            }
            let nodes = runner.pointer("/managers/nodes")?.as_array()?;
            // GitLab may hide managers from a caller who can see the runner.
            if nodes.is_empty() {
                return None;
            }
            let managers = nodes
                .iter()
                .map(parse_manager)
                .collect::<Option<Vec<_>>>()?;
            Some((id, managers))
        })
        .collect())
}

fn parse_manager(node: &Value) -> Option<RunnerManager> {
    let mut node = node.clone();
    let id = node
        .get("id")?
        .as_str()?
        .strip_prefix("gid://gitlab/Ci::RunnerManager/")?
        .parse::<u64>()
        .ok()?;
    let status = node.get("status")?.as_str()?.to_ascii_lowercase();
    for field in [
        "contacted_at",
        "ip_address",
        "version",
        "revision",
        "platform",
        "architecture",
    ] {
        node.get(field)?;
    }
    *node.get_mut("id")? = id.into();
    *node.get_mut("status")? = status.into();
    serde_json::from_value(node).ok()
}
