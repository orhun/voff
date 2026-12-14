//! Model routing (Phase 4). The configuration names up to three model
//! tiers, each a configured provider route and model; every model call
//! goes to the tier its purpose needs:
//!
//! | purpose                                   | tier   |
//! |-------------------------------------------|--------|
//! | Planner turns (planning, gate decisions)  | strong |
//! | implementation items                      | mid    |
//! | LLM review                                | mid    |
//! | LLM review of security-sensitive paths    | strong |
//! | condensing, status summaries              | small  |
//!
//! A role (an agent's name or role) can be pinned to one route, which
//! wins over the tier. A missing tier falls back to the nearest configured
//! one, so a single configured model serves everything. With no routing
//! configured, every agent uses its own provider and model, as before.
use super::*;

/// A model tier.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelTier {
    Strong,
    Mid,
    Small,
}

impl ModelTier {
    /// Tiers to try for this one, nearest first.
    const fn fallbacks(self) -> [Self; 3] {
        match self {
            Self::Strong => [Self::Strong, Self::Mid, Self::Small],
            Self::Mid => [Self::Mid, Self::Strong, Self::Small],
            Self::Small => [Self::Small, Self::Mid, Self::Strong],
        }
    }
}

/// A configured provider route and a model on it.
#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct ModelRoute {
    pub provider: String,
    pub model: String,
}

/// What a model call is for.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum CallPurpose {
    /// A Planner's turn: planning, amending, deciding after a gate,
    /// accepting.
    Planning,
    /// A worker's turn on its item.
    Implementation,
    /// A reviewer's verdict.
    Review,
    /// A verdict on an action that touches security-sensitive paths.
    SensitiveReview,
    /// Shortening a transcript.
    Condense,
    /// Summarizing status.
    StatusSummary,
}

impl CallPurpose {
    /// The tier this purpose uses by default.
    #[must_use]
    pub const fn default_tier(self) -> ModelTier {
        match self {
            Self::Planning | Self::SensitiveReview => ModelTier::Strong,
            Self::Implementation | Self::Review => ModelTier::Mid,
            Self::Condense | Self::StatusSummary => ModelTier::Small,
        }
    }
}

/// Where a call's model came from.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RouteSource {
    /// The role is pinned to this model.
    Pinned,
    /// The tier the purpose needs, or the nearest configured one.
    Tier(ModelTier),
}

/// Tiers and pins from the configuration.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ModelRouting {
    pub tiers: HashMap<ModelTier, ModelRoute>,
    /// Agent name or role → its fixed route.
    pub pins: HashMap<String, ModelRoute>,
    /// A purpose's tier when the configuration overrides its default, for
    /// example planning on the mid tier to save cost.
    pub purposes: HashMap<CallPurpose, ModelTier>,
}

impl ModelRouting {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tiers.is_empty() && self.pins.is_empty()
    }

    /// The tier `purpose` uses: the configured override, else its default.
    #[must_use]
    pub fn tier_for(&self, purpose: CallPurpose) -> ModelTier {
        self.purposes
            .get(&purpose)
            .copied()
            .unwrap_or_else(|| purpose.default_tier())
    }

    /// The configured tier nearest to `tier`, if any is configured.
    #[must_use]
    pub fn nearest(&self, tier: ModelTier) -> Option<(ModelTier, &ModelRoute)> {
        tier.fallbacks()
            .into_iter()
            .find_map(|candidate| self.tiers.get(&candidate).map(|route| (candidate, route)))
    }

    /// The route of a call for `purpose` answered by `agent`; `stronger`
    /// asks for the strong tier whatever the purpose. None when nothing is
    /// configured: the agent's own provider and model answer.
    #[must_use]
    pub fn route(
        &self,
        purpose: CallPurpose,
        agent: &AgentProfile,
        stronger: bool,
    ) -> Option<(ModelRoute, RouteSource)> {
        if let Some(pinned) = self
            .pins
            .get(&agent.name)
            .or_else(|| self.pins.get(&agent.role))
        {
            return Some((pinned.clone(), RouteSource::Pinned));
        }
        let tier = if stronger {
            ModelTier::Strong
        } else {
            self.tier_for(purpose)
        };
        self.nearest(tier)
            .map(|(tier, route)| (route.clone(), RouteSource::Tier(tier)))
    }
}

impl<R: Repository + 'static> Engine<R> {
    /// Route model calls by purpose through the configured tiers and pins.
    /// Every route must name a registered provider.
    pub fn with_model_routing(mut self, routing: ModelRouting) -> Result<Self, EngineError> {
        for route in routing.tiers.values().chain(routing.pins.values()) {
            if !self.providers.contains_key(&route.provider) {
                return Err(EngineError::ProviderRouteNotFound(route.provider.clone()));
            }
        }
        self.model_routing = routing;
        Ok(self)
    }

    /// The provider route and model that answer a call for `purpose` by
    /// `agent`: the routed one, else the agent's own, else the defaults.
    pub(super) fn call_route(
        &self,
        purpose: CallPurpose,
        agent: &AgentProfile,
        stronger: bool,
    ) -> (String, String) {
        if let Some((route, _)) = self.model_routing.route(purpose, agent, stronger) {
            return (route.provider, route.model);
        }
        let provider = if agent.provider.trim().is_empty() {
            self.default_provider.clone()
        } else {
            agent.provider.clone()
        };
        let model = if agent.model.trim().is_empty() {
            self.default_model.clone()
        } else {
            agent.model.clone()
        };
        (provider, model)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(model: &str) -> ModelRoute {
        ModelRoute {
            provider: "p".into(),
            model: model.into(),
        }
    }

    fn agent(name: &str, role: &str) -> AgentProfile {
        AgentProfile {
            id: AgentId::new(),
            name: name.into(),
            role: role.into(),
            provider: "own".into(),
            model: "own-model".into(),
            system_prompt: String::new(),
            tools: vec![],
            max_output_tokens: 1024,
            enabled: true,
            allowed_targets: vec![],
            delegation_limits: None,
        }
    }

    fn three() -> ModelRouting {
        ModelRouting {
            tiers: HashMap::from([
                (ModelTier::Strong, route("strong")),
                (ModelTier::Mid, route("mid")),
                (ModelTier::Small, route("small")),
            ]),
            pins: HashMap::new(),
            purposes: HashMap::new(),
        }
    }

    fn model(routing: &ModelRouting, purpose: CallPurpose, stronger: bool) -> Option<String> {
        routing
            .route(purpose, &agent("Api", "developer"), stronger)
            .map(|(route, _)| route.model)
    }

    #[test]
    fn each_purpose_goes_to_its_default_tier() {
        let routing = three();
        for (purpose, expected) in [
            (CallPurpose::Planning, "strong"),
            (CallPurpose::Implementation, "mid"),
            (CallPurpose::Review, "mid"),
            (CallPurpose::SensitiveReview, "strong"),
            (CallPurpose::Condense, "small"),
            (CallPurpose::StatusSummary, "small"),
        ] {
            assert_eq!(
                model(&routing, purpose, false).as_deref(),
                Some(expected),
                "{purpose:?}"
            );
        }
        // An escalated call asks for the strong tier.
        assert_eq!(
            model(&routing, CallPurpose::Implementation, true).as_deref(),
            Some("strong")
        );
    }

    #[test]
    fn a_pinned_role_keeps_its_model() {
        let mut routing = three();
        routing.pins.insert("reviewer".into(), route("pinned"));
        routing.pins.insert("Api".into(), route("api-pinned"));
        let (by_role, source) = routing
            .route(CallPurpose::Review, &agent("Lead", "reviewer"), false)
            .unwrap();
        assert_eq!(
            (by_role.model.as_str(), source),
            ("pinned", RouteSource::Pinned)
        );
        // A name pin wins over a role pin, and over escalation.
        let (by_name, _) = routing
            .route(CallPurpose::Implementation, &agent("Api", "reviewer"), true)
            .unwrap();
        assert_eq!(by_name.model, "api-pinned");
    }

    #[test]
    fn missing_tiers_fall_back_to_the_nearest_configured_one() {
        let mut routing = ModelRouting::default();
        assert_eq!(model(&routing, CallPurpose::Planning, false), None);
        // One model: everything uses it.
        routing.tiers.insert(ModelTier::Mid, route("only"));
        for purpose in [
            CallPurpose::Planning,
            CallPurpose::Implementation,
            CallPurpose::SensitiveReview,
            CallPurpose::Condense,
        ] {
            assert_eq!(model(&routing, purpose, true).as_deref(), Some("only"));
        }
        // Strong and small: mid work goes up to strong, not down.
        let routing = ModelRouting {
            tiers: HashMap::from([
                (ModelTier::Strong, route("strong")),
                (ModelTier::Small, route("small")),
            ]),
            pins: HashMap::new(),
            purposes: HashMap::new(),
        };
        assert_eq!(
            model(&routing, CallPurpose::Implementation, false).as_deref(),
            Some("strong")
        );
        assert_eq!(
            model(&routing, CallPurpose::Condense, false).as_deref(),
            Some("small")
        );
    }
}
