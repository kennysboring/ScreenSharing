//! The PipeWire client: watches the registry, keeps the links of the [`Graph`]'s plan and hands
//! out the mix of what they bring.
//!
//! What it does to the PipeWire it connects to is one recording node of its own, never connected
//! by the session manager, and links from the captured programs' ports to it. The programs keep
//! the links they have. It writes no metadata (default output, targets) and no volume.
//!
//! Everything runs on the thread that calls [`run`], the audio too: each block is copied off
//! PipeWire's own thread by the library.

use crate::{
    choices::{Choices, Shared},
    graph::{Direction, Ends, Graph, Id, Plan, Port, Program, read_properties},
    hold::{Block, CHANNELS, Hold, RATE},
};
use pipewire::{
    self as pw,
    client::{Client, ClientChangeMask, ClientListener},
    context::ContextRc,
    core::{CoreRc, PW_ID_CORE},
    link::Link,
    main_loop::MainLoopRc,
    node::{Node, NodeChangeMask, NodeListener, NodeState},
    properties::properties,
    registry::{GlobalObject, RegistryRc},
    spa::{self, utils::dict::DictRef},
    stream::{Stream, StreamFlags, StreamRc},
    types::ObjectType,
};
use std::{
    cell::RefCell,
    collections::{BTreeSet, HashMap, HashSet, VecDeque},
    rc::{Rc, Weak},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

/// The node's name, as other programs (a patchbay, `pw-dump`) see it.
pub const NODE_NAME: &str = "screensharing-audio";

const TICK: Duration = Duration::from_millis(10);
/// Between attempts to reach a PipeWire that is gone.
const RECONNECT: Duration = Duration::from_secs(1);
/// A link that could not be made, or that someone removed, is tried again after this.
const RETRY: Duration = Duration::from_secs(1);
/// The list of programs is told once it stops changing for this long: one that opens is unknown
/// until its information comes.
const SETTLE: Duration = Duration::from_millis(200);

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Connected,
    /// PipeWire is gone, was never there, or our node in it broke: tried again until stopped
    Disconnected(String),
    /// The programs playing changed, or whether they are captured
    Programs(BTreeSet<Program>),
    /// Sound of the captured programs, mixed
    Block(Block),
}

#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Whoever holds it too can switch programs while this runs
    pub choices: Shared,
    /// Only tell the programs apart: no node, no links, no sound
    pub list_only: bool,
}

/// CLOCK_MONOTONIC: PipeWire's clock, and the screen capture's.
fn monotonic_now() -> Duration {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid timespec to write into; CLOCK_MONOTONIC always exists on Linux
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    Duration::new(
        ts.tv_sec.max(0) as u64,
        ts.tv_nsec.clamp(0, 999_999_999) as u32,
    )
}

/// Captures until `stop`, connecting again whenever PipeWire goes away. `on_event` runs on this
/// thread, between audio blocks: it must be quick.
pub fn run(options: &Options, stop: &Arc<AtomicBool>, on_event: impl FnMut(Event) + 'static) {
    pw::init();
    let on_event: OnEvent = Rc::new(RefCell::new(on_event));
    while !stop.load(Ordering::Relaxed) {
        let reason = match session(options, stop, &on_event) {
            Ok(reason) => reason,
            Err(e) => e.to_string(),
        };
        if stop.load(Ordering::Relaxed) {
            return;
        }
        on_event.borrow_mut()(Event::Disconnected(reason));
        let mut waited = Duration::ZERO;
        while waited < RECONNECT && !stop.load(Ordering::Relaxed) {
            std::thread::sleep(TICK);
            waited += TICK;
        }
    }
}

type OnEvent = Rc<RefCell<dyn FnMut(Event)>>;

/// A link of ours.
struct OwnLink {
    /// Destroys the link when told to; `None` if it could not be asked for
    proxy: Option<Link>,
    node: Id,
    asked: Duration,
    /// It showed up in the registry: PipeWire joined the ports we meant, and not others that got
    /// their ids since
    seen: bool,
    /// Not there: never made, or removed by someone
    missing: bool,
}

/// What was asked of PipeWire with a `sync`.
enum Question {
    /// Any news from before this block?
    Block(u64),
    /// Was what this taint asked to go removed? The graph says whether it went
    Removal(u64),
}

/// Kept to receive an object's information; dropping it stops that.
enum Watched {
    Client {
        _listener: ClientListener,
        _proxy: Client,
    },
    Node {
        _listener: NodeListener,
        _proxy: Node,
    },
}

struct State {
    core: CoreRc,
    registry: RegistryRc,
    shared: Shared,
    /// The shared ones when `choices_version` was read
    choices: Choices,
    choices_version: u64,
    graph: Graph,
    hold: Hold,
    links: HashMap<Ends, OwnLink>,
    /// Others' links into our node already asked to go
    removed: HashSet<Id>,
    questions: VecDeque<(i32, Question)>,
    /// The programs now, since when, and whether they were told
    programs: (BTreeSet<Program>, Duration, bool),
    /// Our node broke, and why: it stays so, silent, and only a new one captures again. Seen when
    /// the session manager comes back and sets the ports up while they are being linked
    broken: Option<String>,
    on_event: OnEvent,
}

impl State {
    fn emit(&self, event: Event) {
        self.on_event.borrow_mut()(event);
    }

    fn plan(&self) -> Plan {
        self.graph.plan(&self.choices)
    }

    /// Takes what was switched since the last time. Before anything is let out, so that a program
    /// switched off is not in it.
    fn refresh_choices(&mut self) {
        let version = self.shared.version();
        if version == self.choices_version {
            return;
        }
        self.choices_version = version;
        self.choices = self.shared.get();
        self.apply();
        // Whoever switched it waits to see it
        let (_, since, _) = &mut self.programs;
        *since = since.saturating_sub(SETTLE);
    }

    fn ask(&mut self, question: Question) {
        // An error here is the connection's: the core's error event ends the session
        if let Ok(seq) = self.core.sync(0) {
            self.questions.push_back((seq.seq(), question));
        }
    }

    /// The answer to the `sync` numbered `seq`: everything PipeWire had to say before it came.
    fn answered(&mut self, seq: i32) {
        self.refresh_choices();
        let Some(index) = self.questions.iter().position(|(asked, _)| *asked == seq) else {
            return;
        };
        match self.questions.remove(index) {
            Some((_, Question::Block(number))) => {
                for block in self.hold.confirmed(number) {
                    self.emit(Event::Block(block));
                }
            }
            Some((_, Question::Removal(taint))) => {
                let plan = self.plan();
                let gone = self.graph.intruders(&plan).is_empty();
                self.hold.removal_answered(taint, gone, monotonic_now());
            }
            None => {}
        }
    }

    /// Makes the links what the graph now asks for.
    fn apply(&mut self) {
        let plan = self.plan();
        let mut bad = false;

        // First what must go
        let gone: Vec<Ends> = self
            .links
            .keys()
            .filter(|ends| !plan.links.contains_key(ends))
            .copied()
            .collect();
        for ends in gone {
            if let Some(link) = self.links.remove(&ends) {
                // A program that closed took nothing bad with it. One that is still there was
                // found out; and a link never seen may have joined someone else's port
                bad |= !link.seen || self.graph.is_playing(link.node, ends.output);
                self.removed.extend(self.graph.links_between(ends));
                if let Some(proxy) = link.proxy {
                    let _ = self.core.destroy_object(proxy);
                }
            }
        }
        for id in self.graph.intruders(&plan) {
            if self.removed.insert(id) {
                bad = true;
                self.registry.destroy_global(id);
            }
        }
        if bad {
            let taint = self.hold.taint();
            self.ask(Question::Removal(taint));
        }

        let now = monotonic_now();
        if self.programs.0 != plan.programs {
            self.programs = (plan.programs, now, false);
        }

        let Some(own) = self.graph.own() else { return };
        for (ends, node) in plan.links {
            if self.links.contains_key(&ends) {
                continue;
            }
            let properties = properties! {
                "link.output.node" => node.to_string(),
                "link.output.port" => ends.output.to_string(),
                "link.input.node" => own.to_string(),
                "link.input.port" => ends.input.to_string(),
                // Does not keep a silent program's output awake
                "link.passive" => "true",
                // Goes away with us
                "object.linger" => "false",
            };
            let proxy = self.core.create_object::<Link>("link-factory", &properties);
            self.links.insert(
                ends,
                OwnLink {
                    proxy: proxy.ok(),
                    node,
                    asked: now,
                    seen: false,
                    missing: true,
                },
            );
        }
    }

    fn tick(&mut self) {
        self.refresh_choices();
        let now = monotonic_now();
        if let Some(number) = self.hold.to_ask(now) {
            self.ask(Question::Block(number));
        }
        if let Some(taint) = self.hold.to_remove_again(now) {
            let plan = self.plan();
            for id in self.graph.intruders(&plan) {
                self.registry.destroy_global(id);
            }
            self.ask(Question::Removal(taint));
        }
        let (programs, since, told) = &mut self.programs;
        if !*told && now.saturating_sub(*since) >= SETTLE {
            *told = true;
            let programs = programs.clone();
            self.emit(Event::Programs(programs));
        }
        // Ask again for the missing ones
        let before = self.links.len();
        self.links
            .retain(|_, link| !link.missing || now.saturating_sub(link.asked) < RETRY);
        if self.links.len() != before {
            self.apply();
        }
    }

    fn link_added(&mut self, id: Id, ends: Ends, input_node: Id) {
        self.graph.add_link(id, ends, input_node);
        if let Some(link) = self.links.get_mut(&ends) {
            link.seen = true;
            link.missing = false;
        }
    }

    fn removed(&mut self, id: Id) {
        self.removed.remove(&id);
        // Our own link: not wanted any more if the program is going, else tried again
        if let Some(ends) = self.graph.link(id)
            && let Some(link) = self.links.get_mut(&ends)
        {
            link.missing = true;
            link.proxy = None;
            link.asked = monotonic_now();
        }
        self.graph.remove(id);
    }
}

/// One connection, from start to end: why it ended.
fn session(
    options: &Options,
    stop: &Arc<AtomicBool>,
    on_event: &OnEvent,
) -> Result<String, pw::Error> {
    let mainloop = MainLoopRc::new(None)?;
    let context = ContextRc::new(&mainloop, None)?;
    let core = context.connect_rc(None)?;
    let registry = core.get_registry_rc()?;
    let state = Rc::new(RefCell::new(State {
        core: core.clone(),
        registry: registry.clone(),
        shared: options.choices.clone(),
        choices_version: options.choices.version(),
        choices: options.choices.get(),
        graph: Graph::default(),
        hold: Hold::default(),
        links: HashMap::new(),
        removed: HashSet::new(),
        questions: VecDeque::new(),
        programs: (BTreeSet::new(), monotonic_now(), false),
        broken: None,
        on_event: Rc::clone(on_event),
    }));
    let ended = Rc::new(RefCell::new(String::new()));

    let _core_listener = core
        .add_listener_local()
        .done({
            let state = Rc::downgrade(&state);
            move |id, seq| {
                if id == PW_ID_CORE {
                    with(&state, |state| state.answered(seq.seq()));
                }
            }
        })
        .error({
            let mainloop = mainloop.downgrade();
            let ended = Rc::clone(&ended);
            move |id, _seq, res, message| {
                // Any other error is about one request: removing a link that has just gone with
                // its program, or making one to it
                if id == PW_ID_CORE
                    && res == -libc::EPIPE
                    && let Some(mainloop) = mainloop.upgrade()
                {
                    *ended.borrow_mut() = message.to_owned();
                    mainloop.quit();
                }
            }
        })
        .register();

    let watched: Rc<RefCell<HashMap<Id, Watched>>> = Rc::default();
    let _registry_listener = registry
        .add_listener_local()
        .global({
            let state = Rc::downgrade(&state);
            let watched = Rc::clone(&watched);
            let registry = registry.downgrade();
            move |object| {
                if let Some(registry) = registry.upgrade() {
                    let proxy = added(&registry, object, &state);
                    if let Some(proxy) = proxy {
                        watched.borrow_mut().insert(object.id, proxy);
                    }
                }
            }
        })
        .global_remove({
            let state = Rc::downgrade(&state);
            move |id| {
                watched.borrow_mut().remove(&id);
                with(&state, |state| {
                    state.removed(id);
                    state.apply();
                });
            }
        })
        .register();

    let recorder = if options.list_only {
        None
    } else {
        Some(record(core.clone(), &state)?)
    };

    let timer = mainloop.loop_().add_timer({
        let state = Rc::downgrade(&state);
        let mainloop = mainloop.downgrade();
        let ended = Rc::clone(&ended);
        let stop = Arc::clone(stop);
        move |_| {
            if stop.load(Ordering::Relaxed)
                && let Some(mainloop) = mainloop.upgrade()
            {
                mainloop.quit();
                return;
            }
            with(&state, |state| {
                state.tick();
                if let Some(reason) = state.broken.take()
                    && let Some(mainloop) = mainloop.upgrade()
                {
                    *ended.borrow_mut() = reason;
                    mainloop.quit();
                }
            });
        }
    });
    timer
        .update_timer(Some(TICK), Some(TICK))
        .into_result()
        .map_err(pw::Error::SpaError)?;
    on_event.borrow_mut()(Event::Connected);
    mainloop.run();

    drop(recorder);
    let ended = ended.borrow().clone();
    Ok(ended)
}

fn with(state: &Weak<RefCell<State>>, f: impl FnOnce(&mut State)) {
    if let Some(state) = state.upgrade() {
        f(&mut state.borrow_mut());
    }
}

/// An object showed up in the registry. Clients and nodes are asked for the rest of their
/// information, and every change to it.
fn added(
    registry: &RegistryRc,
    object: &GlobalObject<&DictRef>,
    state: &Weak<RefCell<State>>,
) -> Option<Watched> {
    let id = object.id;
    let number = |key: &str| object.props.as_ref()?.get(key)?.parse::<Id>().ok();
    match object.type_ {
        ObjectType::Client => {
            with(state, |state| state.graph.add_client(id));
            let proxy: Client = registry.bind(object).ok()?;
            let state = state.clone();
            let listener = proxy
                .add_listener_local()
                .info(move |info| {
                    // Without the mask the properties are not unchanged but empty
                    if info.change_mask().contains(ClientChangeMask::PROPS)
                        && let Some(properties) = info.props()
                    {
                        with(&state, |state| {
                            state
                                .graph
                                .client_info(id, read_properties(properties.iter()));
                            state.apply();
                        });
                    }
                })
                .register();
            Some(Watched::Client {
                _listener: listener,
                _proxy: proxy,
            })
        }
        ObjectType::Node => {
            with(state, |state| state.graph.add_node(id));
            let proxy: Node = registry.bind(object).ok()?;
            let state = state.clone();
            let listener = proxy
                .add_listener_local()
                .info(move |info| {
                    // The stream itself is not told
                    if let NodeState::Error(e) = info.state() {
                        with(&state, |state| {
                            if state.graph.own() == Some(id) {
                                state.broken = Some(format!("the capture's node broke: {e}"));
                            }
                        });
                    }
                    // Without the mask the properties are not unchanged but empty
                    if info.change_mask().contains(NodeChangeMask::PROPS)
                        && let Some(properties) = info.props()
                    {
                        with(&state, |state| {
                            state
                                .graph
                                .node_info(id, read_properties(properties.iter()));
                            state.apply();
                        });
                    }
                })
                .register();
            Some(Watched::Node {
                _listener: listener,
                _proxy: proxy,
            })
        }
        ObjectType::Port => {
            let properties = object.props.as_ref()?;
            let port = Port {
                node: number("node.id")?,
                direction: match properties.get("port.direction")? {
                    "in" => Direction::Input,
                    "out" => Direction::Output,
                    _ => return None,
                },
                channel: properties.get("audio.channel").unwrap_or("").to_owned(),
                monitor: properties.get("port.monitor") == Some("true"),
            };
            with(state, |state| {
                state.graph.add_port(id, port);
                state.apply();
            });
            None
        }
        ObjectType::Link => {
            let ends = Ends {
                output: number("link.output.port")?,
                input: number("link.input.port")?,
            };
            let input_node = number("link.input.node")?;
            with(state, |state| {
                state.link_added(id, ends, input_node);
                state.apply();
            });
            None
        }
        _ => None,
    }
}

/// Our node: a recording that nobody but us connects to anything.
fn record(
    core: CoreRc,
    state: &Rc<RefCell<State>>,
) -> Result<(pw::stream::StreamListener<()>, StreamRc), pw::Error> {
    let stream = StreamRc::new(
        core,
        NODE_NAME,
        properties! {
            "media.type" => "Audio",
            "media.category" => "Capture",
            "media.class" => "Stream/Input/Audio",
            "node.name" => NODE_NAME,
            // The session manager must not link it: it would to the microphone, or to all that
            // the default output plays
            "node.autoconnect" => "false",
            "node.dont-reconnect" => "true",
            "node.dont-move" => "true",
            // Nor remember its volume and target, nor take it for a use of a headset's microphone
            "state.restore-props" => "false",
            "state.restore-target" => "false",
            "stream.monitor" => "true",
        },
    )?;
    let listener = stream
        .add_local_listener::<()>()
        .state_changed({
            let state = Rc::downgrade(state);
            move |stream, (), _, _| {
                let id = stream.node_id();
                if id != spa::sys::SPA_ID_INVALID {
                    with(&state, |state| {
                        state.graph.set_own(id);
                        state.apply();
                    });
                }
            }
        })
        .process({
            let state = Rc::downgrade(state);
            move |stream, ()| {
                while let Some(block) = next_block(stream) {
                    with(&state, |state| state.hold.push(block, monotonic_now()));
                }
            }
        })
        .register()?;

    let mut info = spa::param::audio::AudioInfoRaw::new();
    info.set_format(spa::param::audio::AudioFormat::F32LE);
    info.set_rate(RATE);
    info.set_channels(CHANNELS as u32);
    let mut position = [0; spa::sys::SPA_AUDIO_MAX_CHANNELS as usize];
    position[0] = spa::sys::SPA_AUDIO_CHANNEL_FL;
    position[1] = spa::sys::SPA_AUDIO_CHANNEL_FR;
    info.set_position(position);
    let format = spa::pod::Value::Object(spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: spa::param::ParamType::EnumFormat.as_raw(),
        properties: info.into(),
    });
    let bytes =
        spa::pod::serialize::PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &format)
            .expect("a fixed format always serializes")
            .0
            .into_inner();
    let pod = spa::pod::Pod::from_bytes(&bytes).expect("a whole pod");
    stream.connect(
        spa::utils::Direction::Input,
        None,
        StreamFlags::MAP_BUFFERS | StreamFlags::DONT_RECONNECT,
        &mut [pod],
    )?;
    Ok((listener, stream))
}

/// The next buffer PipeWire filled, copied; an empty or broken one is an empty block.
fn next_block(stream: &Stream) -> Option<Block> {
    let mut block = Block {
        at: Duration::ZERO,
        samples: Vec::new(),
    };
    // SAFETY: the buffer is ours between dequeue and queue, on the loop's thread. Its first data,
    // if mapped, is `maxsize` bytes long, and the chunk's range is checked against that. Bytes are
    // read one sample at a time, with no alignment assumed.
    unsafe {
        let raw = stream.dequeue_raw_buffer();
        if raw.is_null() {
            return None;
        }
        block.at = Duration::from_nanos((*raw).time);
        let buffer = (*raw).buffer;
        if !buffer.is_null() && (*buffer).n_datas > 0 {
            let data = &*(*buffer).datas;
            if !data.data.is_null() && !data.chunk.is_null() {
                let start = ((*data.chunk).offset as usize).min(data.maxsize as usize);
                let size = ((*data.chunk).size as usize).min(data.maxsize as usize - start);
                let bytes = std::slice::from_raw_parts(data.data.cast::<u8>().add(start), size);
                let (samples, _) = bytes.as_chunks::<{ size_of::<f32>() }>();
                block.samples = samples
                    .iter()
                    .map(|sample| f32::from_le_bytes(*sample))
                    .collect();
            }
        }
        stream.queue_raw_buffer(raw);
    }
    Some(block)
}
