//! Profiles: named sets of the agents xolkit serves, and which skills, plugins and MCP servers
//! are on for each of them. The daemon serves what the active profile has on; switching
//! profiles changes what every open session sees.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::Agent;

/// On or off, per agent. An agent missing here has the item off.
pub type States = BTreeMap<Agent, bool>;

/// What a switch turns on or off.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Skill,
    Plugin,
    Server,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Profile {
    pub name: String,
    /// The agents this profile serves, in display order.
    #[serde(default)]
    pub agents: Vec<Agent>,
    /// By skill folder name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub skills: BTreeMap<String, States>,
    /// By plugin id.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub plugins: BTreeMap<String, States>,
    /// By server name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub servers: BTreeMap<String, States>,
    /// Skills, by folder name, that agents load at the start of every session, without
    /// waiting for a task that matches them. They reach only agents the skill is on for.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub auto: BTreeSet<String>,
    /// Fields of later versions, kept as they are, so saving here doesn't drop them.
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

impl Profile {
    pub fn new(name: impl Into<String>, agents: Vec<Agent>) -> Profile {
        Profile {
            name: name.into(),
            agents,
            ..Profile::default()
        }
    }

    fn items(&self, kind: Kind) -> &BTreeMap<String, States> {
        match kind {
            Kind::Skill => &self.skills,
            Kind::Plugin => &self.plugins,
            Kind::Server => &self.servers,
        }
    }

    fn items_mut(&mut self, kind: Kind) -> &mut BTreeMap<String, States> {
        match kind {
            Kind::Skill => &mut self.skills,
            Kind::Plugin => &mut self.plugins,
            Kind::Server => &mut self.servers,
        }
    }

    pub fn serves(&self, agent: &Agent) -> bool {
        self.agents.contains(agent)
    }

    /// Whether the item is switched on for `agent`, whether or not the profile serves the agent.
    pub fn switched_on(&self, kind: Kind, name: &str, agent: &Agent) -> bool {
        self.items(kind)
            .get(name)
            .and_then(|states| states.get(agent))
            .copied()
            .unwrap_or(false)
    }

    /// Whether `agent` gets the item: the profile serves the agent and has the item on for it.
    pub fn is_on(&self, kind: Kind, name: &str, agent: &Agent) -> bool {
        self.serves(agent) && self.switched_on(kind, name, agent)
    }

    pub fn set(&mut self, kind: Kind, name: &str, agent: Agent, on: bool) {
        self.items_mut(kind)
            .entry(name.to_owned())
            .or_default()
            .insert(agent, on);
    }

    /// Whether agents load the skill at the start of every session.
    pub fn is_auto(&self, skill: &str) -> bool {
        self.auto.contains(skill)
    }

    pub fn set_auto(&mut self, skill: &str, on: bool) {
        if on {
            self.auto.insert(skill.to_owned());
        } else {
            self.auto.remove(skill);
        }
    }

    /// Drops an item that is no longer installed.
    pub fn forget(&mut self, kind: Kind, name: &str) {
        self.items_mut(kind).remove(name);
        if kind == Kind::Skill {
            self.auto.remove(name);
        }
    }

    /// Drops an agent (e.g. a removed alternative config path) from this profile.
    pub fn forget_agent(&mut self, agent: &Agent) {
        self.agents.retain(|a| a != agent);
        for items in [&mut self.skills, &mut self.plugins, &mut self.servers] {
            for states in items.values_mut() {
                states.remove(agent);
            }
            items.retain(|_, states| !states.is_empty());
        }
    }

    /// Turns serving `agent` on or off, keeping agents in `order`.
    pub fn set_agent_in_order(&mut self, agent: Agent, on: bool, order: &[Agent]) {
        self.agents = order
            .iter()
            .filter(|a| {
                if **a == agent {
                    on
                } else {
                    self.agents.contains(a)
                }
            })
            .cloned()
            .collect();
    }

    /// Turns serving `agent` on or off, keeping built-in agents in display order with any custom
    /// agents before `Other`.
    pub fn set_agent(&mut self, agent: Agent, on: bool) {
        let mut order: Vec<Agent> = vec![Agent::Claude, Agent::Codex, Agent::Antigravity];
        for existing in &self.agents {
            if matches!(existing, Agent::Custom(_)) && !order.contains(existing) {
                order.push(existing.clone());
            }
        }
        if matches!(&agent, Agent::Custom(_)) && !order.contains(&agent) {
            order.push(agent.clone());
        }
        order.push(Agent::Other);
        self.set_agent_in_order(agent, on, &order);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn items_are_off_until_turned_on_for_a_served_agent() {
        let mut profile = Profile::new("Work", vec![Agent::Claude]);
        assert!(!profile.is_on(Kind::Skill, "s", &Agent::Claude));
        profile.set(Kind::Skill, "s", Agent::Claude, true);
        profile.set(Kind::Skill, "s", Agent::Codex, true);
        assert!(profile.is_on(Kind::Skill, "s", &Agent::Claude));
        // Codex isn't served, so it gets nothing, but the switch is kept for when it is.
        assert!(!profile.is_on(Kind::Skill, "s", &Agent::Codex));
        assert!(profile.switched_on(Kind::Skill, "s", &Agent::Codex));
        assert!(!profile.is_on(Kind::Server, "s", &Agent::Claude));
        profile.set_auto("s", true);
        assert!(profile.is_auto("s"));
        profile.forget(Kind::Skill, "s");
        assert!(!profile.switched_on(Kind::Skill, "s", &Agent::Claude));
        assert!(!profile.is_auto("s"));
    }

    #[test]
    fn agents_stay_in_display_order() {
        let mut profile = Profile::new("p", vec![]);
        profile.set_agent(Agent::Other, true);
        profile.set_agent(Agent::Custom("claude-two".into()), true);
        profile.set_agent(Agent::Antigravity, true);
        profile.set_agent(Agent::Claude, true);
        assert_eq!(
            profile.agents,
            [
                Agent::Claude,
                Agent::Antigravity,
                Agent::Custom("claude-two".into()),
                Agent::Other
            ]
        );
        profile.set_agent(Agent::Claude, false);
        assert_eq!(
            profile.agents,
            [
                Agent::Antigravity,
                Agent::Custom("claude-two".into()),
                Agent::Other
            ]
        );
    }

    #[test]
    fn saves_agents_by_name() {
        let mut profile = Profile::new("p", vec![Agent::Codex]);
        profile.set(Kind::Plugin, "p@m", Agent::Other, true);
        profile.set(Kind::Skill, "s", Agent::Custom("claude-two".into()), true);
        profile.set_auto("s", true);
        let json = serde_json::to_value(&profile).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "name": "p",
                "agents": ["codex"],
                "skills": {"s": {"claude-two": true}},
                "plugins": {"p@m": {"other": true}},
                "auto": ["s"]
            })
        );
        assert_eq!(serde_json::from_value::<Profile>(json).unwrap(), profile);
        // A field of a later version survives a save here.
        let later = serde_json::json!({"name": "p", "agents": [], "later": {"x": 1}});
        let profile = serde_json::from_value::<Profile>(later.clone()).unwrap();
        assert_eq!(serde_json::to_value(&profile).unwrap(), later);
    }
}
