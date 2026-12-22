use super::*;

impl ActiveToolSchemas {
    /// A lazy view over `tools`; nothing is cloned until the first
    /// [`Self::iter`].
    pub fn new(tools: Arc<ToolRegistry>) -> Self {
        Self {
            tools,
            materialized: Arc::new(std::sync::OnceLock::new()),
            #[cfg(feature = "tool-repair")]
            repair: Arc::new(std::sync::OnceLock::new()),
        }
    }

    pub(crate) fn materialize(&self) -> &MaterializedToolSchemas {
        self.materialized.get_or_init(|| {
            Arc::new(
                self.tools
                    .iter()
                    .map(|tool| {
                        (
                            tool.name().to_owned(),
                            tool.parameters().unwrap_or(JsonValue::Null),
                        )
                    })
                    .collect(),
            )
        })
    }

    /// Iterate the `(name, parameters)` pairs, materializing the map on the
    /// first call. The schema stays borrowed (`&JsonValue`), so a caller that
    /// only needs names never clones a schema.
    pub fn iter(&self) -> std::slice::Iter<'_, (String, JsonValue)> {
        self.materialize().iter()
    }

    /// The repair-facing schema/name snapshot, materialized once per run and
    /// returned by refcount bump. `None` in builds without the builtin (the
    /// field is cfg-gated).
    #[cfg(feature = "tool-repair")]
    pub fn repair_tool_set(&self) -> Arc<RepairToolSet> {
        Arc::clone(self.repair.get_or_init(|| {
            let schemas: Vec<crate::plugins::tool_repair::repair::LiveToolSchema> = self
                .iter()
                .map(|(name, parameters)| {
                    crate::plugins::tool_repair::repair::LiveToolSchema::new(
                        name.clone(),
                        parameters.clone(),
                    )
                })
                .collect();
            let names = schemas
                .iter()
                .map(|tool| tool.name.clone())
                .collect::<std::collections::BTreeSet<String>>();
            Arc::new(RepairToolSet {
                schemas: Arc::new(schemas),
                names: Arc::new(names),
            })
        }))
    }
}
