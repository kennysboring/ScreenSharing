//! What PipeWire says there is (clients, nodes, ports, links), and what the capture should do
//! about it: the links from the allowed programs' ports to its own, and nothing else.
//!
//! Pure: `capture` feeds it the registry's events and carries out its [`Plan`].

use crate::rules::{Allowed, Identity, Playback, Reason, Verdict, decide};
use std::collections::{BTreeMap, BTreeSet, HashMap};

pub type Id = u32;

/// The properties read, and no other: the titles of what plays (`media.name` and the like) never
/// get here.
pub const PROPERTIES: &[&str] = &[
    "application.name",
    "application.process.binary",
    "application.process.id",
    "application.id",
    "pipewire.access.portal.app_id",
    "node.name",
    "node.link-group",
    "media.class",
    "stream.capture.sink",
    "client.id",
];

/// The [`PROPERTIES`] an object has.
pub type Properties = BTreeMap<&'static str, String>;

/// Keeps the [`PROPERTIES`] of `all`.
pub fn read_properties<'a>(all: impl IntoIterator<Item = (&'a str, &'a str)>) -> Properties {
    all.into_iter()
        .filter_map(|(key, value)| {
            let known = PROPERTIES.iter().find(|known| **known == key)?;
            Some((*known, value.to_owned()))
        })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Input,
    Output,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Port {
    pub node: Id,
    pub direction: Direction,
    /// `audio.channel`
    pub channel: String,
    /// `port.monitor`: a copy of what the node plays, not its own sound
    pub monitor: bool,
}

/// A link from an output port to an input port.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Ends {
    pub output: Id,
    pub input: Id,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Link {
    ends: Ends,
    input_node: Id,
}

/// A program that plays sound, and whether it is captured.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Program {
    /// What it calls itself, fit for a terminal
    pub name: String,
    /// Why it is not captured, if it is not
    pub excluded: Option<String>,
}

/// What the capture should be doing now.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Plan {
    /// The links there should be into the capture's ports, all of them
    pub links: BTreeMap<Ends, Id>,
    /// The programs playing, once each, in order of name
    pub programs: BTreeSet<Program>,
}

#[derive(Debug, Default)]
pub struct Graph {
    /// The capture's own node
    own: Option<Id>,
    /// `None` until the client's own information comes
    clients: HashMap<Id, Option<Properties>>,
    nodes: HashMap<Id, Option<Properties>>,
    ports: HashMap<Id, Port>,
    links: HashMap<Id, Link>,
}

const PLAYBACK: &str = "Stream/Output/Audio";
const RECORDING: &str = "Stream/Input/Audio";

impl Graph {
    pub fn set_own(&mut self, node: Id) {
        self.own = Some(node);
    }

    pub fn own(&self) -> Option<Id> {
        self.own
    }

    /// A client that exists, before its information comes: what the registry says of it is not
    /// all there is.
    pub fn add_client(&mut self, id: Id) {
        self.clients.insert(id, None);
    }

    pub fn client_info(&mut self, id: Id, properties: Properties) {
        if let Some(client) = self.clients.get_mut(&id) {
            *client = Some(properties);
        }
    }

    pub fn add_node(&mut self, id: Id) {
        self.nodes.insert(id, None);
    }

    pub fn node_info(&mut self, id: Id, properties: Properties) {
        if let Some(node) = self.nodes.get_mut(&id) {
            *node = Some(properties);
        }
    }

    pub fn add_port(&mut self, id: Id, port: Port) {
        self.ports.insert(id, port);
    }

    pub fn add_link(&mut self, id: Id, ends: Ends, input_node: Id) {
        self.links.insert(id, Link { ends, input_node });
    }

    /// An object is gone. PipeWire gives its id to another later.
    pub fn remove(&mut self, id: Id) {
        self.clients.remove(&id);
        self.nodes.remove(&id);
        self.ports.remove(&id);
        self.links.remove(&id);
    }

    /// Whether `node` is still there with its port `output`, and said whose it is.
    pub fn is_playing(&self, node: Id, output: Id) -> bool {
        let properties = self.nodes.get(&node).and_then(Option::as_ref);
        self.ports
            .get(&output)
            .is_some_and(|port| port.node == node)
            && properties.is_some_and(|properties| self.identities(properties).is_some())
    }

    /// The links there are between `ends`.
    pub fn links_between(&self, ends: Ends) -> impl Iterator<Item = Id> {
        let links = self.links.iter();
        links
            .filter(move |(_, link)| link.ends == ends)
            .map(|(id, _)| *id)
    }

    /// The ends of the link `id`.
    pub fn link(&self, id: Id) -> Option<Ends> {
        self.links.get(&id).map(|link| link.ends)
    }

    /// Links into the capture's node that are not the plan's: someone else's.
    pub fn intruders(&self, plan: &Plan) -> Vec<Id> {
        self.links
            .iter()
            .filter(|(_, link)| Some(link.input_node) == self.own)
            .filter(|(_, link)| !plan.links.contains_key(&link.ends))
            .map(|(id, _)| *id)
            .collect()
    }

    pub fn plan(&self, allowed: &Allowed) -> Plan {
        let streams = |class: &'static str| {
            self.nodes.iter().filter_map(move |(&id, node)| {
                let node = node.as_ref()?;
                let same = node.get("media.class").is_some_and(|c| c == class);
                (same && Some(id) != self.own).then_some((id, node))
            })
        };
        let recording: Vec<Identity> = streams(RECORDING)
            // What records an output's sound does not use the microphone
            .filter(|(_, node)| node.get("stream.capture.sink").is_none_or(|v| v != "true"))
            .flat_map(|(_, node)| match self.identities(node) {
                Some(both) => both.to_vec(),
                // Not known yet whose it is
                None => vec![Identity::default()],
            })
            .collect();

        let mut plan = Plan::default();
        for (id, node) in streams(PLAYBACK) {
            let verdict = self.verdict(node, &recording, allowed);
            plan.programs.insert(Program {
                name: self.label(node),
                excluded: match verdict {
                    Verdict::Capture => None,
                    Verdict::Exclude(reason) => Some(reason.to_string()),
                },
            });
            if verdict == Verdict::Capture {
                plan.links.extend(self.links_from(id));
            }
        }
        plan
    }

    /// A stream says who it belongs to by itself and by its client, and the two can differ: it is
    /// captured only if both may be.
    fn verdict(&self, node: &Properties, recording: &[Identity], allowed: &Allowed) -> Verdict {
        let Some(identities) = self.identities(node) else {
            return Verdict::Exclude(Reason::Unknown);
        };
        identities
            .into_iter()
            .map(|identity| Playback {
                identity,
                in_link_group: node.contains_key("node.link-group"),
            })
            .map(|playback| decide(&playback, recording, allowed))
            .find(|verdict| *verdict != Verdict::Capture)
            .unwrap_or(Verdict::Capture)
    }

    /// Who `node` belongs to: its own word completed by its client's, and the other way round.
    /// `None` without a client, or before the client's information came.
    fn identities(&self, node: &Properties) -> Option<[Identity; 2]> {
        let client = node.get("client.id")?.parse().ok()?;
        let client = self.clients.get(&client)?.as_ref()?;
        Some([identity(node, client), identity(client, node)])
    }

    /// What to call the program in the terminal: its name, with its binary's if they differ.
    /// Control characters are left out (they could redraw the terminal), and long names cut.
    fn label(&self, node: &Properties) -> String {
        let clean = |text: String| -> String {
            text.chars()
                .filter(|c| !c.is_control())
                .take(40)
                .collect::<String>()
                .trim()
                .to_owned()
        };
        let Some([program, _]) = self.identities(node) else {
            return "(unnamed)".to_owned();
        };
        let name = clean(program.name.unwrap_or_default());
        let binary = clean(program.binary.unwrap_or_default());
        match (name.is_empty(), binary.is_empty()) {
            (true, true) => "(unnamed)".to_owned(),
            (true, false) => binary,
            (false, true) => name,
            (false, false) if name.eq_ignore_ascii_case(&binary) => name,
            (false, false) => format!("{name} [{binary}]"),
        }
    }

    /// The links from every channel `node` plays to the capture's two.
    fn links_from(&self, node: Id) -> impl Iterator<Item = (Ends, Id)> {
        let ports = |node: Option<Id>, direction: Direction| {
            self.ports.iter().filter(move |(_, port)| {
                Some(port.node) == node && port.direction == direction && !port.monitor
            })
        };
        ports(Some(node), Direction::Output).flat_map(move |(&output, from)| {
            ports(self.own, Direction::Input)
                .filter(|(_, to)| sides(&from.channel).contains(&to.channel.as_str()))
                .map(move |(&input, _)| (Ends { output, input }, node))
        })
    }
}

fn identity(first: &Properties, second: &Properties) -> Identity {
    let get = |key: &str| {
        [first, second]
            .into_iter()
            .filter_map(|properties| properties.get(key))
            .find(|value| !value.trim().is_empty())
            .cloned()
    };
    Identity {
        name: get("application.name"),
        binary: get("application.process.binary"),
        app_id: get("application.id"),
        portal_app_id: get("pipewire.access.portal.app_id"),
        node_name: get("node.name"),
        pid: get("application.process.id").and_then(|pid| pid.parse().ok()),
    }
}

/// Where a channel goes in stereo. The bass channel and unknown ones are left out.
fn sides(channel: &str) -> &'static [&'static str] {
    match channel {
        "FL" | "SL" | "RL" | "FLC" | "AUX0" => &["FL"],
        "FR" | "SR" | "RR" | "FRC" | "AUX1" => &["FR"],
        "MONO" | "FC" | "RC" => &["FL", "FR"],
        _ => &[],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWN: Id = 1;

    fn properties(pairs: &[(&str, &str)]) -> Properties {
        read_properties(pairs.iter().copied())
    }

    /// The capture's node with its two ports, and nothing else.
    fn graph() -> Graph {
        let mut graph = Graph::default();
        graph.add_node(OWN);
        graph.node_info(OWN, properties(&[("media.class", RECORDING)]));
        graph.set_own(OWN);
        for (id, channel) in [(2, "FL"), (3, "FR")] {
            graph.add_port(id, port(OWN, Direction::Input, channel));
        }
        graph
    }

    fn port(node: Id, direction: Direction, channel: &str) -> Port {
        Port {
            node,
            direction,
            channel: channel.to_owned(),
            monitor: false,
        }
    }

    /// A client `id`, its stream `id + 1` and that one's ports `id + 2` and `id + 3`.
    fn add_program(graph: &mut Graph, id: Id, class: &str, name: &str, binary: &str) {
        graph.add_client(id);
        graph.client_info(id, who(name, binary));
        graph.add_node(id + 1);
        graph.node_info(id + 1, stream(id, class));
        for (port_id, channel) in [(id + 2, "FL"), (id + 3, "FR")] {
            graph.add_port(port_id, port(id + 1, Direction::Output, channel));
        }
    }

    fn who(name: &str, binary: &str) -> Properties {
        properties(&[
            ("application.name", name),
            ("application.process.binary", binary),
        ])
    }

    fn stream(client: Id, class: &str) -> Properties {
        let client = client.to_string();
        properties(&[("media.class", class), ("client.id", &client)])
    }

    fn ends(output: Id, input: Id) -> Ends {
        Ends { output, input }
    }

    fn links(plan: &Plan) -> Vec<Ends> {
        plan.links.keys().copied().collect()
    }

    fn excluded(plan: &Plan, name: &str) -> Option<String> {
        let program = plan.programs.iter().find(|p| p.name == name);
        program.expect("in the list").excluded.clone()
    }

    #[test]
    fn test_only_the_allowed_programs_ports_are_linked() {
        let mut graph = graph();
        add_program(&mut graph, 10, PLAYBACK, "mpv", "mpv");
        add_program(&mut graph, 20, PLAYBACK, "vesktop", "vesktop");
        add_program(&mut graph, 30, "Audio/Sink", "sink", "sink");
        // A copy of what mpv plays is not mpv's own port
        let copy = Port {
            monitor: true,
            ..port(11, Direction::Output, "FL")
        };
        graph.add_port(14, copy);
        let plan = graph.plan(&Allowed::default());
        assert_eq!(links(&plan), [ends(12, 2), ends(13, 3)]);
        assert_eq!(plan.programs.len(), 2, "an output is not a program");
        assert_eq!(excluded(&plan, "mpv"), None);
        assert_eq!(excluded(&plan, "vesktop").as_deref(), Some("Discord"));
    }

    #[test]
    fn test_the_programs_of_this_pc() {
        // As the test of 2026-12-26 showed them
        let mut graph = graph();
        add_program(&mut graph, 10, PLAYBACK, "vesktop", "vesktop");
        add_program(&mut graph, 20, PLAYBACK, "deadlock.exe", "wine64-preloader");
        add_program(&mut graph, 30, PLAYBACK, "Chromium", "steamwebhelper");
        let check = |graph: &Graph| {
            let plan = graph.plan(&Allowed::default());
            assert_eq!(links(&plan), [ends(22, 2), ends(23, 3)]);
            assert_eq!(excluded(&plan, "vesktop").as_deref(), Some("Discord"));
            assert_eq!(excluded(&plan, "deadlock.exe [wine64-preloader]"), None);
            let steam = excluded(&plan, "Chromium [steamwebhelper]");
            assert_eq!(steam.as_deref(), Some("unknown program"));
            plan
        };
        check(&graph);
        // Discord in Wine, playing and on the microphone: the game stays
        add_program(&mut graph, 40, PLAYBACK, "Discord.exe", "wine64-preloader");
        add_program(&mut graph, 50, RECORDING, "Discord.exe", "wine64-preloader");
        let plan = check(&graph);
        let discord = excluded(&plan, "Discord.exe [wine64-preloader]");
        assert_eq!(discord.as_deref(), Some("Discord"));
    }

    #[test]
    fn test_nothing_is_linked_before_the_whole_identity_came() {
        let mut graph = graph();
        let plan = |graph: &Graph| links(&graph.plan(&Allowed::default()));
        graph.add_client(10);
        graph.add_node(11);
        graph.add_port(12, port(11, Direction::Output, "FL"));
        assert_eq!(plan(&graph), [], "no information at all");
        graph.node_info(11, stream(10, PLAYBACK));
        assert_eq!(plan(&graph), [], "the client's is missing");
        graph.client_info(10, properties(&[("application.name", "mpv")]));
        assert_eq!(plan(&graph), [], "the client gave no binary");
        graph.client_info(10, who("mpv", "mpv"));
        assert_eq!(plan(&graph), [ends(12, 2)]);
    }

    #[test]
    fn test_a_program_that_turns_out_to_be_discord_loses_its_links() {
        // By its client or by its stream: either one is enough
        for by_client in [true, false] {
            let mut graph = graph();
            add_program(&mut graph, 10, PLAYBACK, "Game", "game");
            assert_eq!(graph.plan(&Allowed::default()).links.len(), 2);
            if by_client {
                graph.client_info(10, who("Discord", "game"));
            } else {
                let mut node = stream(10, PLAYBACK);
                node.insert("application.name", "Discord".to_owned());
                graph.node_info(11, node);
            }
            assert_eq!(graph.plan(&Allowed::default()).links.len(), 0);
        }
    }

    #[test]
    fn test_a_stream_cannot_hide_its_clients_name() {
        let mut graph = graph();
        add_program(&mut graph, 10, PLAYBACK, "Discord", "Discord");
        let mut node = stream(10, PLAYBACK);
        node.extend(who("Game", "game"));
        graph.node_info(11, node);
        assert_eq!(links(&graph.plan(&Allowed::default())), []);
    }

    #[test]
    fn test_a_program_that_closes_and_opens_again_is_linked_again() {
        let mut graph = graph();
        add_program(&mut graph, 10, PLAYBACK, "mpv", "mpv");
        for id in 10..14 {
            graph.remove(id);
        }
        assert_eq!(graph.plan(&Allowed::default()), Plan::default());
        // The same ids for another program: nothing of mpv's is left in them
        add_program(&mut graph, 10, PLAYBACK, "vesktop", "vesktop");
        assert_eq!(links(&graph.plan(&Allowed::default())), []);
        add_program(&mut graph, 20, PLAYBACK, "mpv", "mpv");
        let plan = graph.plan(&Allowed::default());
        assert_eq!(links(&plan), [ends(22, 2), ends(23, 3)]);
    }

    #[test]
    fn test_an_allowed_browser_is_out_while_something_of_its_records() {
        let allowed = Allowed::new(&["firefox".to_owned()], &[]).unwrap();
        let mut graph = graph();
        add_program(&mut graph, 10, PLAYBACK, "Firefox", "firefox");
        let count = |graph: &Graph| graph.plan(&allowed).links.len();
        // The capture's own recording does not count
        assert_eq!(count(&graph), 2);
        // Another client of the same program
        add_program(&mut graph, 20, RECORDING, "Firefox", "firefox");
        assert_eq!(count(&graph), 0);
        // Recording an output's sound is not the microphone
        let mut node = stream(20, RECORDING);
        node.insert("stream.capture.sink", "true".to_owned());
        graph.node_info(21, node);
        assert_eq!(count(&graph), 2);
        // A recording that has not said whose it is could be the browser's
        graph.add_client(30);
        graph.add_node(31);
        graph.node_info(31, stream(30, RECORDING));
        assert_eq!(count(&graph), 0);
        graph.client_info(30, who("obs", "obs"));
        assert_eq!(count(&graph), 2);
    }

    #[test]
    fn test_someone_elses_link_into_the_capture_is_an_intruder() {
        let mut graph = graph();
        add_program(&mut graph, 10, PLAYBACK, "mpv", "mpv");
        add_program(&mut graph, 20, "Audio/Sink", "sink", "sink");
        let plan = graph.plan(&Allowed::default());
        graph.add_link(40, ends(12, 2), OWN);
        graph.add_link(41, ends(22, 2), OWN);
        // A link that is not into the capture is nobody's business here
        graph.add_link(42, ends(12, 99), 21);
        assert_eq!(graph.intruders(&plan), [41]);
        // The plan's own link becomes one when the program may no longer be captured
        graph.client_info(10, who("Discord", "Discord"));
        let mut both = graph.intruders(&graph.plan(&Allowed::default()));
        both.sort_unstable();
        assert_eq!(both, [40, 41]);
    }

    #[test]
    fn test_channels_go_to_their_side() {
        assert_eq!(sides("MONO"), ["FL", "FR"]);
        assert_eq!(sides("RL"), ["FL"]);
        assert_eq!(sides("SR"), ["FR"]);
        assert!(sides("LFE").is_empty());
        assert!(sides("").is_empty());
    }

    #[test]
    fn test_titles_are_not_read_and_names_are_fit_for_a_terminal() {
        let read = properties(&[
            ("media.name", "a title"),
            ("node.description", "a title"),
            ("application.name", "mpv"),
        ]);
        assert_eq!(read.len(), 1);
        let mut graph = graph();
        let name = "\x1b[2Jevil\nname that goes on and on and on and on and on";
        add_program(&mut graph, 10, PLAYBACK, name, "x");
        let plan = graph.plan(&Allowed::default());
        let label = &plan.programs.first().unwrap().name;
        assert!(label.starts_with("[2Jevilname"), "{label:?}");
        assert!(label.chars().count() <= 44, "{label:?}");
        assert!(!label.chars().any(char::is_control));
    }
}
