//! MCP server for Arin.
//!
//! Translates MCP tool calls into protocol messages on the daemon socket. It holds no
//! state of its own beyond a session: it is a socket client like any other, and adds no
//! capability the protocol does not already expose.
//!
//! # One session for the process
//!
//! Annotations live as long as the session that made them, so the server opens one on the
//! first tool call and keeps it for as long as the client holds the server open. That is
//! what lets an agent leave a mark up across several turns of a conversation. The CLI's
//! `--hold` exists because a one-shot command has the opposite problem.
//!
//! # Connecting late
//!
//! An MCP client spawns this server once, usually at launch, and marks it failed for the
//! rest of the session if it exits. So the server starts whether or not the daemon is up,
//! and a missing daemon is a tool error the agent can relay rather than a session with no
//! Arin in it. A daemon that restarts is reconnected to on the next call, with a new
//! session, since the old one's marks went with the process that drew them.
//!
//! # Why the tools are not named after the messages
//!
//! `point_at` rather than `point`, `annotate` rather than `textbox`. A tool name is read
//! by a model deciding what to reach for, so it is named after the intent. Mapping those
//! onto wire messages is this crate's job, and nothing above it needs to know.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::path::PathBuf;
use std::sync::Arc;

use arin_core::Client;
use arin_protocol::{
    Anchor, Arrow, ArrowEnd, Clear, ClientMessage, DaemonMessage, DisplayId, Highlight,
    InvalidationReason, LogicalRect, Point, Textbox,
};
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::{Json, Parameters};
use rmcp::model::{Implementation, ServerCapabilities, ServerConfig};
use rmcp::{ErrorData, ServerHandler, schemars, tool, tool_handler, tool_router};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

/// The MCP tool names this server exposes.
///
/// Named after what an agent is trying to do, not after the protocol message underneath,
/// so intents phrase naturally in a model's own words. `point_at` reads better in a tool
/// call than `point`, and `annotate` is what an agent reaches for when it wants to leave
/// an explanation rather than a mark.
pub mod tools {
    /// Put the orb on a target. Maps to `point`.
    pub const POINT_AT: &str = "point_at";
    /// Outline a region. Maps to `highlight`.
    pub const HIGHLIGHT: &str = "highlight";
    /// Place explanatory text. Maps to `textbox`.
    pub const ANNOTATE: &str = "annotate";
    /// Draw an arrow from one place to another. Maps to `arrow`.
    pub const DRAW_ARROW: &str = "draw_arrow";
    /// Remove annotations. Maps to `clear`.
    pub const CLEAR: &str = "clear";
    /// Raise an application's windows. Maps to `focus`.
    ///
    /// The one tool here that changes the user's screen rather than what is drawn over it,
    /// and the only one a daemon refuses by configuration rather than by fault.
    pub const BRING_TO_FRONT: &str = "bring_to_front";
    /// Block until the user has a window in front of them. Maps to `await_window`.
    ///
    /// The only tool that waits for a person. Everything else here reports on the screen as
    /// it is; this one exists because a drawn instruction is useless if nothing notices
    /// whether it was followed.
    pub const WAIT_UNTIL_SHOWING: &str = "wait_until_showing";

    /// Every tool name, for registration and for tests.
    pub const ALL: &[&str] = &[
        POINT_AT,
        HIGHLIGHT,
        ANNOTATE,
        DRAW_ARROW,
        CLEAR,
        BRING_TO_FRONT,
        WAIT_UNTIL_SHOWING,
    ];
}

/// The name this server reports to the daemon on `session_start`.
pub const CLIENT_NAME: &str = "arin-mcp";

/// What the model is told about Arin before it has called anything.
///
/// A constant rather than a literal inside `get_info`, because this is the only part of
/// Arin that decides whether an agent reaches for it at all, and it should be findable and
/// testable rather than buried in a trait impl.
///
/// Three things it has to carry, and the reason each is here:
///
/// **When to draw.** Registering the tools gives an agent the ability and no occasion to
/// use it. Without a disposition written down, a model that could point never does.
///
/// **How to aim.** Nothing here can see the screen: there is no `capture` tool and no
/// `displays` tool, on purpose, since Arin holds the Screen Recording grant and a client
/// does not. So an agent has to be told which target form is reachable from what it knows,
/// or it reaches for `query`, gets `no_resolver`, and stops trying.
///
/// **What a refusal means.** A tool error that reads as a dead end costs Arin the rest of
/// the session.
///
/// It is injected into every session that loads this server, so length is a real cost paid
/// on every request. `the_instructions_stay_short_enough_to_carry` is the ceiling.
pub const INSTRUCTIONS: &str = "\
Arin draws on the user's screen so you can show them what you mean instead of describing \
it. Point at the line you are explaining, outline the region you are discussing, place a \
note beside what it describes, draw an arrow when one place leads to another. It draws \
only: it never clicks, types, or scrolls, so use it to direct attention rather than to \
act.

When to use it. The first time you explain something the user can see on their screen, \
annotate it as you go, and tell them once that they can ask you to stop. After that, \
follow their lead: keep annotating if they engaged with it, and stop if they ignored it or \
asked you to. Do not annotate work they cannot see, and do not announce that you are about \
to draw.

Only the desktop in front of them. Arin cannot see or draw on another one, and a mark \
placed for something the user swipes away from goes as they leave. If your target is \
elsewhere, `bring_to_front` raises the app you name; if that comes back refused, ask them \
to switch to it themselves.

How to aim. Holding a screenshot of one whole display, measure the target in it, pass `at` \
as percentages of the image like \"27%,9%\", and name the display the screenshot came \
from. That is as exact as your measurement and needs to know nothing about the display's \
size. Without a screenshot, pass `at` as a named position like \"top-right\". Pass `x` and \
`y` only once you know the display's logical size, which every result reports next to \
`display_scale`, the number that turns screenshot pixels into logical points. Pass `query` \
only if the user has configured a resolver: without one it comes back `no_resolver`, and \
the answer is to aim another way rather than to try the same call again.

Clear your marks once they no longer describe what is on screen.";

/// What a drawing tool hands back.
///
/// The annotation id, so a later `clear` can name this mark specifically, and the display
/// it landed on. The display carries the scale, which is what a client working from a
/// screenshot needs in order to send logical points next time rather than pixels.
#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct Drawn {
    /// Identifies this annotation, for a later `clear`.
    pub annotation_id: String,
    /// Logical width of the display it was drawn on.
    pub display_width: Option<f64>,
    /// Logical height of the display it was drawn on.
    pub display_height: Option<f64>,
    /// Backing scale. Divide screenshot pixels by this to get logical points.
    pub display_scale: Option<f64>,
    /// Milliseconds before the pen starts drawing this mark.
    ///
    /// Arin draws marks on stroke by stroke with one pen, so a mark sent while another is
    /// still going down waits its turn. Absent when the mark appears at once.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub starts_in_ms: Option<u64>,
    /// Milliseconds the pen takes to draw this mark once it starts.
    ///
    /// Add `starts_in_ms` to get when the mark is finished, for example to say "this one"
    /// as it lands. A time to live counts from then. Absent when the mark appears at once.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reveal_ms: Option<u64>,
    /// Marks of yours that went away since your last call, and why.
    ///
    /// Empty almost always. A non-empty list means the screen moved on without you: the
    /// user scrolled, what was under the mark changed, a time to live ran out, they
    /// cleared the overlay themselves, or Arin restarted and took every mark with it.
    /// Anything you were relying on being visible is not.
    pub gone: Vec<Gone>,
}

/// A mark that is no longer on screen.
#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct Gone {
    /// The annotation that went away, if it was a single one.
    pub annotation_id: Option<String>,
    /// Why: `scroll`, `content_changed`, `ttl`, `cleared`, `display_change`, or
    /// `session_end`.
    ///
    /// `content_changed` means what was under the mark is different now: a video, a tab
    /// switch, a window in front of it. Look at the screen again before drawing it again.
    pub reason: String,
}

/// What `clear` hands back.
#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct Cleared {
    /// Whether the daemon accepted the request.
    pub cleared: bool,
    /// Marks of yours that had already gone away on their own. See [`Drawn::gone`].
    pub gone: Vec<Gone>,
}

/// Arguments to `point_at`.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct PointAtArgs {
    /// Horizontal position in logical points, from the left of the display. Pair with
    /// `y`, or omit both and use `at`.
    #[serde(default)]
    pub x: Option<f64>,
    /// Vertical position in logical points, from the top of the display. Pair with `x`,
    /// or omit both and use `at`.
    #[serde(default)]
    pub y: Option<f64>,
    /// A position named relative to the display, for when you have not measured it: one
    /// of "top-left", "top", "top-right", "left", "center", "right", "bottom-left",
    /// "bottom", "bottom-right", or a pair like "50%,30%". Use instead of x and y.
    #[serde(default)]
    pub at: Option<String>,
    /// What to point at, described in words, for example "the Submit button". Use this
    /// instead of x and y when you cannot see the screen. The daemon takes a screenshot
    /// and locates it, which needs a resolver to have been configured and takes a second
    /// or two. It fails rather than guessing when the thing is not on screen.
    #[serde(default)]
    pub query: Option<String>,
    /// Short caption drawn beside the orb, for example "Save".
    #[serde(default)]
    pub label: Option<String>,
    /// Remove the mark automatically this many seconds after it is finished drawing. Omit
    /// to leave it up until you clear it or the session ends.
    #[serde(default)]
    pub ttl_seconds: Option<f64>,
    /// Display to draw on. Omit for the primary display.
    #[serde(default)]
    pub display: Option<u32>,
}

/// Arguments to `highlight`.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct HighlightArgs {
    /// Left edge in logical points. Give all four of x, y, width and height, or use
    /// `query` instead.
    #[serde(default)]
    pub x: Option<f64>,
    /// Top edge in logical points.
    #[serde(default)]
    pub y: Option<f64>,
    /// Width in logical points.
    #[serde(default)]
    pub width: Option<f64>,
    /// Height in logical points.
    #[serde(default)]
    pub height: Option<f64>,
    /// What to outline, described in words, for example "the error message". Use this
    /// instead of the coordinates when you cannot see the screen. The daemon takes a
    /// screenshot and locates it, which needs a resolver to have been configured.
    #[serde(default)]
    pub query: Option<String>,
    /// Short caption drawn against the region.
    #[serde(default)]
    pub label: Option<String>,
    /// Remove the mark automatically this many seconds after it is finished drawing. Omit
    /// to leave it up until you clear it or the session ends.
    #[serde(default)]
    pub ttl_seconds: Option<f64>,
    /// Display to draw on. Omit for the primary display.
    #[serde(default)]
    pub display: Option<u32>,
}

/// Arguments to `annotate`.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct AnnotateArgs {
    /// Left edge in logical points.
    pub x: f64,
    /// Top edge in logical points.
    pub y: f64,
    /// Width in logical points.
    pub width: f64,
    /// Height in logical points.
    pub height: f64,
    /// The text to display. Rendered as a read-only panel, never an input.
    pub text: String,
    /// What the text is for: "note" for an explanation read beside something, the
    /// default, or "guide" for an instruction drawn larger and centred, for someone
    /// about to act on it.
    #[serde(default)]
    pub style: Option<String>,
    /// Remove the mark automatically this many seconds after it is finished drawing. Omit
    /// to leave it up until you clear it or the session ends.
    #[serde(default)]
    pub ttl_seconds: Option<f64>,
    /// Display to draw on. Omit for the primary display.
    #[serde(default)]
    pub display: Option<u32>,
}

/// Arguments to `draw_arrow`.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct DrawArrowArgs {
    /// Where the arrow starts, horizontally, in logical points. Pair with `from_y`, or
    /// omit both and use `from`.
    #[serde(default)]
    pub from_x: Option<f64>,
    /// Where the arrow starts, vertically, in logical points. Pair with `from_x`.
    #[serde(default)]
    pub from_y: Option<f64>,
    /// Where the arrow starts, as a position relative to the display: a name like
    /// "bottom-left", or percentages of it like "20%,80%". Use instead of from_x and
    /// from_y.
    #[serde(default)]
    pub from: Option<String>,
    /// Where the arrow points, horizontally, in logical points. Pair with `to_y`, or
    /// omit both and use `to`.
    #[serde(default)]
    pub to_x: Option<f64>,
    /// Where the arrow points, vertically, in logical points. Pair with `to_x`.
    #[serde(default)]
    pub to_y: Option<f64>,
    /// Where the arrow points, as a position relative to the display, in the same forms
    /// as `from`. Use instead of to_x and to_y.
    #[serde(default)]
    pub to: Option<String>,
    /// How far the shaft bows off the straight line, as a fraction of its length,
    /// between -1 and 1. Zero is straight, positive bows right of travel, negative
    /// left. Omit for a natural curve.
    #[serde(default)]
    pub bow: Option<f64>,
    /// Remove the mark automatically this many seconds after it is finished drawing. Omit
    /// to leave it up until you clear it or the session ends.
    #[serde(default)]
    pub ttl_seconds: Option<f64>,
    /// Display to draw on. Omit for the primary display.
    #[serde(default)]
    pub display: Option<u32>,
}

/// Arguments to `bring_to_front`.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct BringToFrontArgs {
    /// The application to raise, by visible name or bundle identifier.
    pub app: String,
}

/// What `bring_to_front` hands back.
#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct Raised {
    /// The application that actually came forward.
    ///
    /// The name is matched loosely, so this can differ from what was asked for. Worth
    /// reading before telling the user what happened.
    pub app: String,
    /// Annotations that went away while this call was in flight.
    ///
    /// Activation changes the whole screen, so anything already drawn is on its way out.
    pub gone: Vec<Gone>,
}

/// Arguments to `wait_until_showing`.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct WaitUntilShowingArgs {
    /// The application to wait for, named as for `bring_to_front`.
    pub app: String,
    /// How long to wait before giving up, in seconds. Omit for the daemon's own bound.
    #[serde(default)]
    pub timeout_seconds: Option<f64>,
}

/// What `wait_until_showing` hands back.
#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct Arrived {
    /// Whether the window turned up before the wait ran out.
    ///
    /// `false` means the user did not go where they were asked. That is an outcome rather
    /// than a fault: they may not have understood, may have decided otherwise, or may have
    /// walked away. Ask, do not repeat the same instruction louder.
    pub arrived: bool,
    /// Annotations that went away while waiting.
    ///
    /// Usually everything: arriving means the screen changed completely, which is what
    /// invalidates a mark. Anything drawn before the wait is gone by the time it returns.
    pub gone: Vec<Gone>,
}

/// Arguments to `clear`.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ClearArgs {
    /// The annotation to remove. Omit to remove everything this session drew.
    #[serde(default)]
    pub annotation_id: Option<String>,
}

/// The daemon connection, opened by the first tool call that needs one.
struct Link {
    socket: PathBuf,
    /// `None` until the first call, and again after the connection is lost.
    client: Option<Client>,
    /// A connection holding a session was lost, and no result has said so yet.
    lost: bool,
}

impl Link {
    /// One request and its reply, connecting first if there is no connection.
    ///
    /// Any failure here is the transport's, since a refusal by the daemon arrives as a
    /// reply. Either way the stream can no longer be trusted to pair a reply with its
    /// request, so the connection is dropped and the next call opens a fresh one.
    async fn send(&mut self, message: ClientMessage) -> Result<DaemonMessage, ErrorData> {
        let client = match self.client.take() {
            Some(client) => client,
            None => self.open().await?,
        };
        let client = self.client.insert(client);

        match client.send(message).await {
            Ok(reply) => Ok(reply),
            Err(e) => {
                tracing::warn!(error = %e, "lost the connection to the daemon");
                self.client = None;
                self.lost = true;
                Err(ErrorData::internal_error(
                    format!("the arin daemon: {e}"),
                    None,
                ))
            }
        }
    }

    /// Connect and open a session.
    async fn open(&self) -> Result<Client, ErrorData> {
        let mut client = Client::connect_to(&self.socket).await.map_err(|e| {
            ErrorData::internal_error(
                format!(
                    "could not reach the arin daemon on {}; is `arin daemon` running? ({e}) \
                     Once it is, call again: this server connects on its own.",
                    self.socket.display()
                ),
                None,
            )
        })?;
        let session = client.start_session(CLIENT_NAME).await.map_err(|e| {
            ErrorData::internal_error(format!("the arin daemon refused the session: {e}"), None)
        })?;
        tracing::info!(%session, "connected to the daemon");
        Ok(client)
    }
}

/// The MCP server.
#[derive(Clone)]
pub struct Arin {
    /// One connection, shared across tool calls.
    ///
    /// The socket is a request and reply stream with no message ids, so a second call
    /// writing while the first is waiting would read the other's reply. The lock is what
    /// makes concurrent tool calls safe, and it is held only across a single round trip.
    link: Arc<Mutex<Link>>,
    tool_router: ToolRouter<Self>,
}

#[tool_router]
impl Arin {
    /// A server for the daemon on `socket`, which it connects to on the first tool call.
    pub fn new(socket: impl Into<PathBuf>) -> Self {
        Self {
            link: Arc::new(Mutex::new(Link {
                socket: socket.into(),
                client: None,
                lost: false,
            })),
            tool_router: Self::tool_router(),
        }
    }

    /// Put the orb on a point on screen.
    #[tool(
        name = "point_at",
        description = "Point at something on the user's screen. Puts a glowing orb on the \
                       given position with an optional caption. Three ways to say where, \
                       and exactly one per call. `at` takes a named position like \
                       \"top-right\", or percentages of the display like \"27%,9%\": \
                       measured off a screenshot of that same display, the percentage form \
                       is as exact as your measurement and needs to know nothing about the \
                       display's size, which makes it the one to reach for when you can see \
                       the screen. Both sides need the sign, so \"27,9\" is refused. `x` and \
                       `y` are logical points from the top-left, which is screenshot pixels \
                       divided by the display scale reported back to you. `query` describes \
                       the target in words, like \"the Submit button\", and needs a resolver \
                       the user has configured."
    )]
    async fn point_at(
        &self,
        Parameters(args): Parameters<PointAtArgs>,
    ) -> Result<Json<Drawn>, ErrorData> {
        let mut point = match (args.x, args.y, args.at, args.query) {
            (Some(x), Some(y), None, None) => Point::at(x, y, display(args.display)),
            (None, None, Some(at), None) => Point::named(at, display(args.display)),
            (None, None, None, Some(query)) => Point::query(query, display(args.display)),
            _ => {
                return Err(ErrorData::invalid_params(
                    "point_at wants exactly one of: x and y together, at, or query",
                    None,
                ));
            }
        };
        point.label = args.label;
        point.ttl_ms = ttl_ms(args.ttl_seconds)?;
        self.draw(ClientMessage::Point(point)).await
    }

    /// Outline a region on screen.
    #[tool(
        name = "highlight",
        description = "Outline a rectangular region of the user's screen, with an \
                       optional caption. Use this for an area and point_at for a spot. \
                       Two ways to say where, and exactly one per call: all four of x, y, \
                       width and height in logical points from the top-left of the display, \
                       or `query` describing the region in words, like \"the error \
                       message\", which needs a resolver the user has configured. There is \
                       deliberately no `at` here, because a named position is a spot rather \
                       than an area, so a region has to be measured. Turn screenshot pixels \
                       into logical points by dividing by the `display_scale` that any \
                       earlier result reported."
    )]
    async fn highlight(
        &self,
        Parameters(args): Parameters<HighlightArgs>,
    ) -> Result<Json<Drawn>, ErrorData> {
        let mut highlight = match (args.x, args.y, args.width, args.height, args.query) {
            (Some(x), Some(y), Some(width), Some(height), None) => {
                Highlight::over(LogicalRect::new(x, y, width, height), display(args.display))
            }
            (None, None, None, None, Some(query)) => Highlight::query(query, display(args.display)),
            _ => {
                return Err(ErrorData::invalid_params(
                    "highlight wants either x, y, width and height together, or query on \
                     its own",
                    None,
                ));
            }
        };
        highlight.label = args.label;
        highlight.ttl_ms = ttl_ms(args.ttl_seconds)?;
        self.draw(ClientMessage::Highlight(highlight)).await
    }

    /// Place a block of explanatory text.
    #[tool(
        name = "annotate",
        description = "Place a block of explanatory text on the user's screen. Display \
                       only: it is never an input, and the user cannot click or type into \
                       it. Use it for a sentence or two of explanation, in logical points \
                       beside whatever it describes rather than over it, since a box on top \
                       of the thing you are explaining hides it. Logical points only, so \
                       divide screenshot pixels by the `display_scale` that any earlier \
                       result reported. `style` says what the text is for: \"note\", the \
                       default, sits quietly beside what it explains, and \"guide\" is for \
                       an instruction the user should act on now, drawn larger and \
                       centred, worth a roomier rect. Pick by intent, not by taste."
    )]
    async fn annotate(
        &self,
        Parameters(args): Parameters<AnnotateArgs>,
    ) -> Result<Json<Drawn>, ErrorData> {
        let style = match args.style.as_deref() {
            None | Some("note") => None,
            Some("guide") => Some(arin_protocol::TextboxStyle::Guide),
            Some(other) => {
                return Err(ErrorData::invalid_params(
                    format!("style must be \"note\" or \"guide\", got {other:?}"),
                    None,
                ));
            }
        };
        let anchor = Anchor::new(
            LogicalRect::new(args.x, args.y, args.width, args.height),
            display(args.display),
        );
        let mut textbox = Textbox::new(anchor, args.text).with_ttl_ms(ttl_ms(args.ttl_seconds)?);
        if let Some(style) = style {
            textbox = textbox.with_style(style);
        }
        self.draw(ClientMessage::Textbox(textbox)).await
    }

    /// Draw an arrow from one place to another.
    #[tool(
        name = "draw_arrow",
        description = "Draw an arrow between two places on the user's screen. The head \
                       sits at the `to` end, so use it when direction matters: from a \
                       caption to the thing it describes, from where the user is to where \
                       you are sending them, along the way a value flows. Each end takes \
                       one form: `from`/`to` as a named position like \"bottom-left\" or \
                       percentages of the display like \"70%,30%\", measured off a \
                       screenshot of it, or `from_x`/`from_y` and `to_x`/`to_y` in logical \
                       points, which is screenshot pixels divided by the display scale \
                       reported back to you. Curved by default, the way a person draws \
                       one. Pass `bow: 0` for a ruled straight arrow, or up to 1 to bow \
                       right of travel and -1 to bow left, as a fraction of the arrow's \
                       length. Prefer point_at for one spot and highlight for an area: an \
                       arrow earns its ink when the relationship between two places is \
                       the thing being shown."
    )]
    async fn draw_arrow(
        &self,
        Parameters(args): Parameters<DrawArrowArgs>,
    ) -> Result<Json<Drawn>, ErrorData> {
        let end = |x: Option<f64>, y: Option<f64>, at: Option<String>, which: &str| match (x, y, at)
        {
            (Some(x), Some(y), None) => Ok(ArrowEnd::coords(x, y)),
            (None, None, Some(at)) => Ok(ArrowEnd::named(at)),
            _ => Err(ErrorData::invalid_params(
                format!(
                    "draw_arrow wants exactly one of: {which}_x and {which}_y \
                         together, or {which}"
                ),
                None,
            )),
        };
        let mut arrow = Arrow::new(
            display(args.display),
            end(args.from_x, args.from_y, args.from, "from")?,
            end(args.to_x, args.to_y, args.to, "to")?,
        );
        arrow.bow = args.bow;
        arrow.ttl_ms = ttl_ms(args.ttl_seconds)?;
        self.draw(ClientMessage::Arrow(arrow)).await
    }

    /// Bring an application's windows to the front.
    #[tool(
        name = "bring_to_front",
        description = "Bring an application's windows to the front of the user's screen, \
                       following them to another desktop if that is where it is. For when \
                       what you want to point at is not on the desktop in front of them: \
                       Arin can only mark the visible one, so raise the app first and then \
                       point. Name it as a person would, like \"Slack\", or by bundle \
                       identifier, or by what a window is showing, like \"Gmail\" for a \
                       browser tab: prefer whatever the user already has open over sending \
                       them somewhere new. Only apps with an open window can be raised, and \
                       a name matching several is refused without saying which, so narrow \
                       it or ask the user rather than probing for the list. This moves what \
                       the user is looking at and takes their keyboard with it, so do it \
                       when they asked to be shown something, not to browse. Many users \
                       leave it switched off, and it then comes back not_permitted: ask \
                       them to switch to the app themselves rather than calling again. \
                       Nothing is moved, resized, or closed. When the result carries a \
                       `profile`, the target is in a browser window that raising the app \
                       cannot switch to, so annotate the screen with how to get there \
                       rather than only saying it. Keep that note to one short instruction, \
                       under about eight words: it is read at a glance by somebody about to \
                       act, not studied. Then call wait_until_showing and continue when \
                       they arrive. Do not guess a direction. Arin cannot tell which \
                       desktop a window is on, or whether it is minimised, so say to switch \
                       desktops, never `to your left`."
    )]
    async fn bring_to_front(
        &self,
        Parameters(args): Parameters<BringToFrontArgs>,
    ) -> Result<Json<Raised>, ErrorData> {
        let focus = arin_protocol::Focus { app: args.app };

        match self.round_trip(ClientMessage::Focus(focus)).await? {
            DaemonMessage::Ack(ack) => Ok(Json(Raised {
                // Falls back to nothing rather than failing a call that already moved the
                // user's screen. An older daemon acking without this still did the thing.
                app: ack.activated.map(|a| a.app).unwrap_or_default(),
                gone: self.gone().await,
            })),
            other => Err(refused(other)),
        }
    }

    /// Block until an application's window is in front of the user.
    #[tool(
        name = "wait_until_showing",
        description = "Wait until the user has an app's window in front of them, then \
                       return. Use it after telling someone to go somewhere you cannot take \
                       them, such as another desktop or another browser profile window: \
                       draw the instruction, call this, and carry on when it returns \
                       arrived. Without it you are guessing that they moved, and anything \
                       you draw next lands on a screen they never left. Blocks for up to \
                       30 seconds by default. `arrived: false` means they did not go: ask \
                       what happened rather than repeating yourself. Everything you drew is \
                       gone by the time this returns, because arriving changes the whole \
                       screen, so draw again afterwards rather than assuming a mark \
                       survived."
    )]
    async fn wait_until_showing(
        &self,
        Parameters(args): Parameters<WaitUntilShowingArgs>,
    ) -> Result<Json<Arrived>, ErrorData> {
        let timeout_ms = match args.timeout_seconds {
            Some(seconds) if seconds.is_finite() && seconds > 0.0 => {
                Some((seconds * 1000.0).ceil() as u64)
            }
            Some(_) => {
                return Err(ErrorData::invalid_params(
                    "timeout_seconds must be a positive number",
                    None,
                ));
            }
            None => None,
        };
        let wait = arin_protocol::AwaitWindow {
            app: args.app,
            timeout_ms,
        };

        match self.round_trip(ClientMessage::AwaitWindow(wait)).await? {
            DaemonMessage::Ack(ack) => Ok(Json(Arrived {
                arrived: ack.appeared.unwrap_or_default(),
                gone: self.gone().await,
            })),
            other => Err(refused(other)),
        }
    }

    /// Remove annotations this session drew.
    #[tool(
        name = "clear",
        description = "Remove annotations. Clears one mark by id, or every mark this \
                       session drew when no id is given. Only ever affects your own marks."
    )]
    async fn clear(
        &self,
        Parameters(args): Parameters<ClearArgs>,
    ) -> Result<Json<Cleared>, ErrorData> {
        let clear = match args.annotation_id {
            Some(id) => Clear::one(arin_protocol::AnnotationId::new(id)),
            None => Clear::all(),
        };

        match self.round_trip(ClientMessage::Clear(clear)).await? {
            DaemonMessage::Ack(_) => Ok(Json(Cleared {
                cleared: true,
                gone: self.gone().await,
            })),
            other => Err(refused(other)),
        }
    }

    /// Drain whatever the daemon pushed while we were not looking.
    ///
    /// MCP has no way for a server to interrupt a model, so an invalidation cannot be
    /// delivered when it happens. It rides along with the next tool result instead, which
    /// is the first moment the model is listening anyway.
    ///
    /// A lost connection is reported here too, as one `session_end` with no id, because
    /// every mark the old session drew went with the daemon that drew it.
    async fn gone(&self) -> Vec<Gone> {
        let mut link = self.link.lock().await;
        let mut gone: Vec<Gone> = link
            .client
            .as_mut()
            .map(Client::take_invalidations)
            .unwrap_or_default()
            .into_iter()
            .map(|event| Gone {
                annotation_id: event.annotation_id.map(|id| id.to_string()),
                reason: reason_name(&event.reason),
            })
            .collect();
        if std::mem::take(&mut link.lost) {
            gone.push(Gone {
                annotation_id: None,
                reason: reason_name(&InvalidationReason::SessionEnd),
            });
        }
        gone
    }

    /// Send a drawing message and describe what landed.
    async fn draw(&self, message: ClientMessage) -> Result<Json<Drawn>, ErrorData> {
        match self.round_trip(message).await? {
            DaemonMessage::Ack(ack) => {
                let display = ack.display;
                let gone = self.gone().await;
                Ok(Json(Drawn {
                    // A drawing ack always carries an id. Reporting an empty one beats
                    // failing a call whose mark is already on screen.
                    annotation_id: ack
                        .annotation_id
                        .map(|id| id.to_string())
                        .unwrap_or_default(),
                    display_width: display.map(|d| d.logical_size[0]),
                    display_height: display.map(|d| d.logical_size[1]),
                    display_scale: display.map(|d| d.scale),
                    starts_in_ms: ack.starts_in_ms,
                    reveal_ms: ack.reveal_ms,
                    gone,
                }))
            }
            other => Err(refused(other)),
        }
    }

    /// One request and its reply, holding the socket for the round trip.
    ///
    /// A connection opened by an earlier call may belong to a daemon that has since
    /// restarted, and nothing notices until it is used. So a failure on one of those is
    /// retried once on a fresh connection, which makes a restart cost the agent its marks
    /// and nothing else. A failure on a connection this call opened is not retried.
    async fn round_trip(&self, message: ClientMessage) -> Result<DaemonMessage, ErrorData> {
        let mut link = self.link.lock().await;
        let reused = link.client.is_some();
        match link.send(message.clone()).await {
            Err(_) if reused => link.send(message).await,
            result => result,
        }
    }
}

// Pointed at the stored router rather than the macro's default, which is to build a
// fresh one on every call. The tool set is fixed at construction, so rebuilding it per
// request is work with no result.
#[tool_handler(router = self.tool_router)]
impl ServerHandler for Arin {
    fn get_info(&self) -> ServerConfig {
        // Not `Implementation::from_build_env`, which would report the SDK's version
        // rather than Arin's. `ServerConfig` is `#[non_exhaustive]`, hence field by field.
        let server_info = Implementation::new(CLIENT_NAME, env!("CARGO_PKG_VERSION"));

        let mut info = ServerConfig::default();
        info.capabilities = ServerCapabilities::builder().enable_tools().build();
        info.server_info = server_info;
        info.instructions = Some(INSTRUCTIONS.into());
        info
    }
}

/// The display a client named, or the default when it named none.
fn display(display: Option<u32>) -> DisplayId {
    display.map_or(DisplayId::DEFAULT, DisplayId)
}

/// Convert a time to live from the seconds a model thinks in to the milliseconds the
/// protocol carries.
///
/// Refused here rather than at the daemon so the model is told which argument was wrong
/// and in what unit. A NaN or a negative number reaching the wire would come back as a
/// schema error naming `ttl_ms`, a field the tool does not have.
fn ttl_ms(seconds: Option<f64>) -> Result<Option<u64>, ErrorData> {
    let Some(seconds) = seconds else {
        return Ok(None);
    };
    if !seconds.is_finite() || seconds <= 0.0 {
        return Err(ErrorData::invalid_params(
            format!("ttl_seconds must be a positive number of seconds, got {seconds}"),
            None,
        ));
    }
    // Rounds up, so a sub-millisecond request asks for the shortest life the wire can
    // express rather than zero, which the daemon refuses.
    Ok(Some(((seconds * 1000.0).ceil() as u64).max(1)))
}

/// The wire spelling of an invalidation reason, which is what [`Gone::reason`] documents.
fn reason_name(reason: &InvalidationReason) -> String {
    match serde_json::to_value(reason) {
        Ok(serde_json::Value::String(name)) => name,
        _ => format!("{reason:?}"),
    }
}

/// Turn a refusal into an MCP error the agent can act on.
///
/// The daemon's own message is passed through rather than summarised. Its errors say what
/// was wrong with the request, which is exactly what a model needs in order to send a
/// better one, and rewording it here would only lose detail.
fn refused(reply: DaemonMessage) -> ErrorData {
    match reply {
        DaemonMessage::Error(e) => {
            ErrorData::invalid_params(format!("arin refused this: {} ({})", e.msg, e.code), None)
        }
        DaemonMessage::Invalidated(inv) => ErrorData::internal_error(
            format!("the mark went away immediately: {:?}", inv.reason),
            None,
        ),
        DaemonMessage::Ack(_) => {
            ErrorData::internal_error("the daemon acked twice, which should not happen", None)
        }
    }
}

/// Run the MCP server on stdio until the client closes it.
///
/// This is the whole of what the `arin mcp` subcommand does. It lives here rather than in
/// the CLI so that the MCP wiring stays in the MCP crate, and it takes a socket path
/// rather than finding one itself so that `--socket` reaches it like every other command.
///
/// The caller owns logging, and owes this one thing: nothing may be written to stdout.
/// Stdout is the MCP transport, and a stray line on it corrupts the stream.
pub async fn serve(socket: &std::path::Path) -> anyhow::Result<()> {
    use anyhow::Context as _;
    use rmcp::ServiceExt as _;

    tracing::info!(socket = %socket.display(), tools = ?tools::ALL, "serving MCP on stdio");

    // Runs until the client closes stdin, which is how an MCP client says it is done.
    // Ending here drops the session, and the daemon clears whatever it drew shortly
    // after, so a client going away does not leave marks on the user's screen.
    let service = Arin::new(socket)
        .serve(rmcp::transport::stdio())
        .await
        .context("could not start the MCP server on stdio")?;

    service.waiting().await.context("the MCP server stopped")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn tool_names_are_unique() {
        let mut sorted = tools::ALL.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), tools::ALL.len());
    }

    /// What an agent actually sends is JSON against the generated schema, so the query
    /// form is only real if it survives deserialisation under that name.
    #[test]
    fn a_query_reaches_the_tools_that_take_one() {
        let point: PointAtArgs =
            serde_json::from_value(serde_json::json!({ "query": "the Submit button" }))
                .expect("point_at accepts a described target");
        assert_eq!(point.query.as_deref(), Some("the Submit button"));
        assert_eq!((point.x, point.y), (None, None));

        let region: HighlightArgs =
            serde_json::from_value(serde_json::json!({ "query": "the error message" }))
                .expect("highlight accepts a described region");
        assert_eq!(region.query.as_deref(), Some("the error message"));
        assert_eq!(region.width, None);
    }

    /// Making the rectangle optional so a query can replace it must not make a partial
    /// rectangle acceptable. Three of four numbers is a caller bug, not a region.
    #[test]
    fn coordinates_still_come_as_a_complete_set() {
        let partial: HighlightArgs =
            serde_json::from_value(serde_json::json!({ "x": 10.0, "y": 20.0, "width": 30.0 }))
                .expect("it parses, and the handler is what refuses it");
        assert_eq!(partial.height, None);
        assert!(
            matches!(
                (
                    partial.x,
                    partial.y,
                    partial.width,
                    partial.height,
                    partial.query
                ),
                (Some(_), Some(_), Some(_), None, None)
            ),
            "the handler's match arms are what turn this into an error"
        );
    }

    /// Coordinates and a description are two answers to the same question.
    #[test]
    fn a_query_alongside_coordinates_is_still_expressible_and_refused_later() {
        let both: PointAtArgs = serde_json::from_value(
            serde_json::json!({ "x": 1.0, "y": 2.0, "query": "the Submit button" }),
        )
        .expect("nothing stops a client sending both");
        // No arm of the handler's match accepts this shape, which is where it is caught.
        assert!(both.x.is_some() && both.query.is_some());
    }

    #[test]
    fn tool_names_are_snake_case() {
        for name in tools::ALL {
            assert!(
                name.chars().all(|c| c.is_ascii_lowercase() || c == '_'),
                "{name} is not snake_case"
            );
        }
    }

    /// What is registered and what is documented must not drift apart.
    #[test]
    fn every_documented_tool_is_registered() {
        let mut registered: Vec<String> = Arin::tool_router()
            .list_all()
            .into_iter()
            .map(|t| t.name.to_string())
            .collect();
        registered.sort();

        let mut documented: Vec<String> = tools::ALL.iter().map(|&t| t.to_string()).collect();
        documented.sort();

        assert_eq!(registered, documented);
    }

    /// Every tool has to describe itself, since the description is what a model reads
    /// when it decides whether this is the tool it wants.
    #[test]
    fn every_tool_describes_itself() {
        for tool in Arin::tool_router().list_all() {
            let described = tool.description.as_ref().is_some_and(|d| d.len() > 40);
            assert!(described, "{} needs a description", tool.name);
        }
    }

    /// A client checks each result against the tool's output schema, and reports one that
    /// does not match as a failed call whatever it did on screen. The emptiest result is
    /// the one to check, because it is what almost every call returns, and a field dropped
    /// when empty is still a field the schema requires.
    #[test]
    fn the_emptiest_result_carries_what_its_schema_requires() {
        fn emptiest(tool: &str) -> Value {
            let result = match tool {
                tools::POINT_AT | tools::HIGHLIGHT | tools::ANNOTATE | tools::DRAW_ARROW => {
                    serde_json::to_value(Drawn {
                        annotation_id: "a_1".into(),
                        display_width: None,
                        display_height: None,
                        display_scale: None,
                        starts_in_ms: None,
                        reveal_ms: None,
                        gone: Vec::new(),
                    })
                }
                tools::CLEAR => serde_json::to_value(Cleared {
                    cleared: true,
                    gone: Vec::new(),
                }),
                tools::BRING_TO_FRONT => serde_json::to_value(Raised {
                    app: String::new(),
                    gone: Vec::new(),
                }),
                tools::WAIT_UNTIL_SHOWING => serde_json::to_value(Arrived {
                    arrived: false,
                    gone: Vec::new(),
                }),
                other => panic!("{other} needs a result here"),
            };
            result.expect("a result serialises")
        }

        for tool in Arin::tool_router().list_all() {
            let schema = tool.output_schema.as_ref().expect("an output schema");
            let required = schema
                .get("required")
                .and_then(Value::as_array)
                .expect("a list of required fields");
            let result = emptiest(&tool.name);

            for field in required.iter().filter_map(Value::as_str) {
                assert!(
                    result.get(field).is_some(),
                    "{} requires `{field}` and returned {result}",
                    tool.name
                );
            }
        }
    }

    /// The promise a user is really deciding about when they leave a daemon holding Screen
    /// Recording running. It is in the instructions because that is where a model reads it
    /// and repeats it, and nothing else in this crate stops it being edited away.
    #[test]
    fn the_instructions_carry_the_draw_only_promise() {
        assert!(
            INSTRUCTIONS.contains("never clicks, types, or scrolls"),
            "the draw-only promise left the instructions"
        );
    }

    /// Registering the tools gives an agent the ability and no occasion to use it. These
    /// two sentences are the whole difference between a model that points unprompted and
    /// one that never does, so they are pinned rather than left to a reviewer to notice.
    #[test]
    fn the_instructions_say_when_to_draw_and_when_to_stop() {
        assert!(
            INSTRUCTIONS.contains("The first time you explain something the user can see"),
            "nothing tells the model when to reach for Arin"
        );
        assert!(
            INSTRUCTIONS.contains("follow their lead"),
            "nothing tells the model to stop when the user is not interested"
        );
    }

    /// Nothing here can see the screen, so an agent that is not told which target form is
    /// reachable reaches for `query`, gets `no_resolver` back, and gives up on Arin for the
    /// rest of the session. Each of these three is one branch of that decision.
    #[test]
    fn the_instructions_teach_every_way_to_aim() {
        for taught in [
            // Exact, and the only precise form available with no resolver.
            "percentages of the image",
            // The fallback when the agent cannot see the screen at all.
            "named position",
            // The refusal that would otherwise read as a dead end.
            "no_resolver",
        ] {
            assert!(
                INSTRUCTIONS.contains(taught),
                "the instructions never mention {taught:?}, so a model has one fewer way \
                 to aim than Arin actually offers"
            );
        }

        assert!(
            INSTRUCTIONS.contains("aim another way rather than to try the same call again"),
            "a refusal has to point somewhere, or the model retries it or abandons Arin"
        );
    }

    /// Injected into every session that loads this server, so length is paid on every
    /// request rather than once. A ceiling turns "these grew again" into a failing test
    /// rather than something a reviewer has to keep noticing.
    #[test]
    fn the_instructions_stay_short_enough_to_carry() {
        let length = INSTRUCTIONS.len();
        assert!(
            length < 1800,
            "the instructions are {length} characters, which is more context than this \
             server has earned in every session. Cut before adding."
        );
    }

    /// Desktops share one set of coordinates, so a mark aimed at one nobody is looking at
    /// lands over unrelated content on the desktop in front of them and is taken down as
    /// they swipe. Nothing in the daemon can fix that, so the agent has to not aim there.
    #[test]
    fn the_instructions_say_arin_only_reaches_the_visible_desktop() {
        assert!(
            INSTRUCTIONS.contains("Only the desktop in front of them"),
            "an agent told nothing about desktops will point at one the user has left"
        );
        assert!(
            INSTRUCTIONS.contains("ask them to switch"),
            "knowing it cannot reach the other desktop is only useful with the way out"
        );
    }

    /// Raising the app is the better way out, but it is off for most people, so an agent
    /// that only knows about the tool would give up on the refusal instead of falling back
    /// to the thing that always works.
    #[test]
    fn the_instructions_offer_both_ways_off_the_visible_desktop() {
        assert!(
            INSTRUCTIONS.contains("bring_to_front"),
            "an agent that is not told the tool exists will never reach for it"
        );
        assert!(
            INSTRUCTIONS.contains("refused"),
            "the tool is off by default, so a refusal is the common case rather than an \
             error worth stopping on"
        );
    }

    /// Arin cannot tell which desktop a window is on, whether it is minimised, or whether
    /// it is merely buried: every desktop on a display shares one set of coordinates and no
    /// public API distinguishes the three. A model asked to guide someone will happily
    /// invent "to your left", and a confidently wrong direction is worse than none.
    #[test]
    fn the_tool_forbids_inventing_a_direction() {
        let described = tool_description(tools::BRING_TO_FRONT);
        assert!(
            described.contains("Do not guess a direction"),
            "nothing else stops a model pointing the user the wrong way: {described}"
        );
        assert!(
            described.contains("annotate"),
            "the way out of an unreachable window is drawing it on the screen, which is \
             the one thing this server is for: {described}"
        );
    }

    /// An instruction on screen is read by somebody mid-action, not studied. Left to
    /// itself a model writes a paragraph, which is slower to act on than the thing it is
    /// explaining and covers what it is explaining too.
    #[test]
    fn guidance_is_told_to_be_one_short_instruction() {
        let described = tool_description(tools::BRING_TO_FRONT);
        assert!(
            described.contains("eight words"),
            "a length nobody can argue with beats `keep it brief`: {described}"
        );
    }

    /// Drawing an instruction and carrying on assumes it was followed, which is how the
    /// next mark lands on a screen the user never left.
    #[test]
    fn an_instruction_is_paired_with_waiting_for_it_to_be_followed() {
        assert!(
            tool_description(tools::BRING_TO_FRONT).contains("wait_until_showing"),
            "an agent that does not know it can wait will guess instead"
        );
        let waiting = tool_description(tools::WAIT_UNTIL_SHOWING);
        assert!(
            waiting.contains("arrived: false"),
            "not arriving is an outcome to handle, not an error to retry: {waiting}"
        );
        assert!(
            waiting.contains("gone"),
            "arriving changes the whole screen, so every earlier mark is already gone: \
             {waiting}"
        );
    }

    /// The one tool that changes the user's screen rather than what is over it. An agent
    /// that reads its description as "raises a window" and nothing more will use it to
    /// browse, so the description has to carry what it costs.
    #[test]
    fn bringing_an_app_forward_says_what_it_takes_with_it() {
        let described = tool_description(tools::BRING_TO_FRONT);
        assert!(
            described.contains("keyboard"),
            "raising an app redirects whatever the user is typing, got {described}"
        );
        assert!(
            described.contains("not_permitted"),
            "the refusal is the common case and an agent should not retry into it, got \
             {described}"
        );
        assert!(
            described.contains("moved, resized, or closed"),
            "the boundary is the product, and it belongs where a model will read it, got \
             {described}"
        );
    }

    /// `point_at` takes a named position and `highlight` does not, deliberately, because a
    /// name is a spot and a region has to be measured. A description that implied otherwise
    /// would produce calls the daemon refuses.
    #[test]
    fn only_the_tool_that_has_named_positions_offers_them() {
        assert!(
            tool_description(tools::POINT_AT).contains("27%,9%"),
            "point_at has to teach the percentage form, which is the only exact way to aim \
             without a resolver"
        );
        assert!(
            tool_description(tools::HIGHLIGHT).contains("no `at` here"),
            "highlight has no named position, and saying nothing invites the call anyway"
        );
    }

    /// An arrow is the one mark with a direction, and the direction is the first thing a
    /// model gets wrong: nothing else says which end grows the head. The bow's sign has
    /// the same problem one step later.
    #[test]
    fn the_arrow_tool_says_which_end_is_the_head_and_what_the_bow_means() {
        let described = tool_description(tools::DRAW_ARROW);
        assert!(
            described.contains("head") && described.contains("`to`"),
            "nothing else tells a model which way its arrow will point: {described}"
        );
        assert!(
            described.contains("bow: 0"),
            "a straight arrow has to be reachable from the description alone: {described}"
        );
        assert!(
            described.contains("Curved by default"),
            "a model that expects a ruled line will read the curve as a miss: {described}"
        );
    }

    /// The percentage form is the precise way to aim without a resolver, and an arrow
    /// needs it twice. A description that only taught coordinates would leave
    /// screenshot-equipped agents with no exact way to place either end.
    #[test]
    fn the_arrow_tool_teaches_the_percentage_form_for_both_ends() {
        let described = tool_description(tools::DRAW_ARROW);
        assert!(
            described.contains("70%,30%"),
            "the percentage form is the aiming form worth teaching: {described}"
        );
        assert!(
            described.contains("`from`") && described.contains("`to`"),
            "both ends take it, and saying so once per end is what stops a mixed call \
             being guessed at: {described}"
        );
    }

    /// Two styles exist so a model picks by intent. A description that never says what
    /// "guide" is for leaves every box a note, which is the state this field replaced.
    #[test]
    fn the_annotate_tool_says_when_to_write_a_guide() {
        let described = tool_description(tools::ANNOTATE);
        assert!(
            described.contains("\"guide\"") && described.contains("act on now"),
            "nothing else tells a model an instruction deserves the louder box: {described}"
        );
        assert!(
            described.contains("Pick by intent"),
            "style is semantic, and left unsaid it becomes a taste knob: {described}"
        );
    }

    /// What a model actually reads before deciding to call something.
    fn tool_description(name: &str) -> String {
        Arin::tool_router()
            .list_all()
            .into_iter()
            .find(|tool| tool.name == name)
            .and_then(|tool| tool.description.as_ref().map(|d| d.to_string()))
            .unwrap_or_else(|| panic!("{name} is registered and described"))
    }

    /// An agent that omits the display should still draw somewhere.
    #[test]
    fn an_unnamed_display_falls_back_to_the_default() {
        assert_eq!(display(None), DisplayId::DEFAULT);
        assert_eq!(display(Some(214)), DisplayId(214));
    }

    /// `gone` documents the wire names, and `Debug` lowercased reads `displaychange`.
    #[test]
    fn a_reason_is_reported_by_its_wire_name() {
        assert_eq!(
            reason_name(&InvalidationReason::DisplayChange),
            "display_change"
        );
        assert_eq!(reason_name(&InvalidationReason::SessionEnd), "session_end");
        assert_eq!(
            reason_name(&InvalidationReason::ContentChanged),
            "content_changed"
        );
        assert_eq!(
            reason_name(&InvalidationReason::Unknown("occluded".into())),
            "occluded",
            "a reason from a newer daemon is passed on as it was sent"
        );
    }

    #[test]
    fn a_refusal_carries_the_daemons_own_words() {
        let error = refused(DaemonMessage::Error(arin_protocol::ProtocolError::new(
            arin_protocol::ErrorCode::UnknownDisplay,
            "no display with id 9",
        )));
        assert!(
            error.message.contains("no display with id 9"),
            "the daemon's message should survive, got {:?}",
            error.message
        );
        assert!(
            error.message.contains("unknown_display"),
            "the wire code should survive, got {:?}",
            error.message
        );
    }
}
