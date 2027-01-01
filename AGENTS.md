# AGENTS.md

Context file for coding agents working on Arin. Read this before touching anything.
Keep it current: if you change architecture, protocol, or a decision recorded here, update this file in the same commit.

---

## What Arin is

Arin is a local daemon that draws on the user's screen. Any AI agent can drive it over a small JSON protocol or through MCP. It points at things, highlights regions, writes explanatory text boxes, and draws freehand paths. It is the visual layer a teaching agent uses when it wants to say "look at this part".

Name: Arin, from Annotation Rendering INterface.

**What Arin is not, and must never become:**

| Not | Why |
|---|---|
| An input actuator | No synthetic clicks, keystrokes, scrolls, or typing. Ever. This is the product boundary and the trust story. Anything that calls CGEventPost, SendInput, or uinput does not belong in this repo. |
| A window manager | Arin may bring an application forward and may do nothing else to a window. No moving, resizing, closing, or arranging. Those need Accessibility, which Arin promises never to hold, and `plan/SECURITY.md` leans on that promise being kept. Anything that calls AXUIElement does not belong in this repo. |
| A network service | The daemon binds a Unix domain socket only. It never opens a listening network port. |
| An AI | Arin holds no model, no prompt, no reasoning. Intelligence lives in the client. |
| A telemetry collector | Zero analytics, zero phone home, zero accounts. |

If a task seems to require breaking one of these, stop and ask. Do not work around them.

CI enforces the first two with a grep for input-synthesis and Accessibility APIs. If that check fires on something you wrote, the feature belongs in a different project.

Activation is the one thing Arin does that is neither drawing nor reading, and it is worth knowing why it is allowed at all. It is not a privilege: any process running as the user can raise an application with no grant of any kind, so Arin holds nothing there that a client lacks. What it costs is surprise rather than privilege, which is why it is off unless the daemon was started with `--allow-activation`, and why the switch is a setting rather than a prompt. See `arin_core::Config::allow_activation`.

---

## Architecture

```
CLIENTS (not ours)
Claude Code, Cursor, Cline, custom agents, arin CLI
        |
        |  MCP (stdio)          JSON lines over Unix socket
        v                                v
  +-----------+                   +--------------+
  | arin-mcp  | ----------------> |  arin-core   |
  +-----------+                   |              |
                                  |  protocol    |  auth, schema, sessions
                                  |  engine      |  annotation state, anchors
                                  |  traits      |  Renderer, Capture, Resolver
                                  +------+-------+
                                         |
                     +-------------------+------------------+
                     v                                      v
              +-------------+                       +--------------+
              |  arin-mac   |                       |  arin-linux  |  (v2)
              |  objc2      |                       |  wgpu        |
              |  NSPanel+CA |                       |  layer shell |
              |  SCKit      |                       |  portal      |
              +-------------+                       +--------------+
```

### Crate map

| Crate | Contents | Platform code | State |
|---|---|---|---|
| `arin-protocol` | Message types, schema validation, version negotiation. Pure types, no IO. | no | done for 0.1 |
| `arin-core` | Daemon. Socket server, auth, session and annotation state machine, anchor model, scroll invalidation loop. Depends on traits only. | no | done for 0.1 |
| `arin-resolve` | `Resolver` registry and adapters. The only crate that reaches the network. | no | registry plus the Claude adapter |
| `arin-mac` | `Renderer` and `Capture` impls. NSPanel, Core Animation, ScreenCaptureKit via objc2. | macOS | done for 0.1 |
| `arin-linux` | Renderer via wgpu on wlr layer shell. Capture via xdg desktop portal. v2. | Linux | empty |
| `arin-win` | Layered window renderer, DXGI capture. v2. | Windows | empty |
| `arin-mcp` | MCP server. Translates MCP tool calls into socket messages. A library, served by `arin mcp`. 0.2. | no | seven tools over stdio, connects to the daemon on the first call |
| `arin` | Facade library published to crates.io. Re-exports `arin-protocol` under the plain name. | no | published |
| `arin-cli` | The `arin` binary, the only one in the workspace: daemon control, MCP, debug commands, scripting client. | no | working |

The platform seams all live in `arin-core`, matching the diagram: `Renderer`, `Capture`, `Resolver` and `Approver` in `traits.rs`, and `Permissions` in `permission.rs` beside the `Access` states it answers in. `arin-resolve` holds the registry and the adapters that implement `Resolver`, not the trait itself.

`Permissions` is the one seam a port should read before writing any of it. `arin-core/src/permission.rs` carries the three rules a screen capture permission has to keep, and each of them is there because breaking it produced a bug that was invisible from the outside.

### Hard dependency rules

1. `arin-core` and `arin-protocol` must compile and pass tests on Linux CI with no platform crate in the tree. If you add a Mac dependency to core, CI breaks and that is intended.
2. Platform crates depend on core. Core never depends on a platform crate. Wire concrete impls in the binary only.
3. `arin-protocol` has no IO and no async runtime. It is types and validation.

### Coordinates

**Every coordinate in the protocol is a logical point paired with an explicit `display_id`.** Never physical pixels. Physical conversion happens inside platform crates and nowhere else.

This is the single largest source of bugs in this class of software. Retina screenshots come back at 2x while the overlay draws in points. Mixed DPI multi monitor setups compound it. If you find yourself dividing by a scale factor outside a platform crate, something is wrong.

---

## Build and test

```
cargo test --workspace          # everything, headless, no display needed
cargo clippy --workspace --all-targets
cargo fmt --all
just ci                         # all of CI, with CI's environment, before you push
```

`just ci` is the one to run before handing work back. It mirrors `.github/workflows/ci.yml`
job for job and exports what that workflow exports, `RUSTFLAGS: -D warnings` above all, so a
warning fails locally exactly where it would fail there. A bare `cargo test --workspace` does
not set it and will pass over warnings CI rejects. The Linux half of CI is `just ci-linux`,
which runs those jobs in a container; `just ci` calls it when Docker is up and says plainly
that it skipped them when it is not. Run it before pushing anything that touches a
`#[cfg(target_os = ...)]` block, because the other side of that cfg is the code no macOS
build compiles and a binding only the macOS branch reads is dead code on Linux.

`nix develop` gets you a shell with that toolchain and the tools the justfile reaches for.
It is offered rather than required: Arin is developed here with rustup and the system
Xcode, and what the shell has to stay is one in which `just ci` passes.

To exercise the daemon without a renderer:

```
cargo run --bin arin -- --socket /tmp/a.sock daemon --headless
cargo run --bin arin -- --socket /tmp/a.sock point 412 88 --display 1 --label Save
```

The whole state machine is testable with no display: platform behaviour arrives through traits, and the integration tests wire up fakes. Rendering gets screenshot diffs later. Grounding accuracy gets a proper eval set when the resolver lands in 0.3.

Internal planning notes live in `plan/`, which is gitignored. It holds the roadmap, the wire protocol draft, and the brand spec. If you need to know what ships when, or what the protocol is supposed to say, look there.

---

## Protocol

JSON lines over the Unix socket. Every message carries a `v` field. The wire protocol is the public contract, and it is SemVer'd.

Client to daemon:

```
session_start  {client_name}              -> {session_id}
point          {x, y, display_id, label?} raw coordinates, client did its own grounding
point          {query, display_id}        natural language target, needs resolver (0.3+)
highlight      {rect | query, display_id, label?}
textbox        {rect | anchor, text, style?}  display only, never an input widget. style: note | guide
draw           {path: [pts], style?}
arrow          {from, to, bow?, style?}   each end [x,y] or a named position, head at `to`
clear          {annotation_id | all}
session_end
```

Daemon to client:

```
ack          {annotation_id | session_id, resolved_coords?, confidence?, display?, starts_in_ms?, reveal_ms?}
invalidated  {reason: scroll | content_changed | display_change | session_end | ttl | cleared}
error        {code, msg}
```

Error codes are additive within a major version and an unknown one is carried rather than
rejected, so a client from a future minor version reads a code this build has never heard
of. `not_permitted` is the newest: a query form refused because the user has not allowed
grounding, which is a different thing from `no_resolver` and the only one of the two a
client can do something about.

Every annotation carries an anchor descriptor `{screen_rect, display_id, content_hash?}`. From 0.3 all three are used: `content_hash` holds a coarse record of what the mark was drawn over, and the daemon re-reads it after following a scroll to check the mark landed on the same content. It is opaque and clients must not construct or interpret one.

Marks are moved silently. A scroll that the daemon can follow produces no wire traffic at all, because nothing the client asked for has stopped being true. Only a mark that could not be followed is announced, with `invalidated`.

Unknown fields are ignored and unknown message types return an error rather than closing the connection, so a client from a future minor version keeps working.

---

## Rendering

**Only one visual primitive is implemented in code: the orb.** Three concentric radial gradients plus a particle emitter.

**And there is only one of it, for the whole system.** The orb is Arin's pointer, not a mark. It has a single existence however many displays are attached, it draws attention to one place at a time, and it moves between screens the way a mouse pointer does. It belongs to the renderer host rather than to any one overlay window, and a flight that crosses a screen boundary is cut into one segment per window so it reads as one continuous movement. An orb per display would mean pointing at a second screen left the first one behind, and two orbs on screen say there are two agents.

Marks are the opposite: a highlight, a text box, a path, and a point's caption stay on the screen they were drawn on. So a second `point` moving the orb off the first is correct, and leaves no residue behind it. Nothing about this is in the protocol, because a pointer position is not an annotation.

The phoenix logo is a static brand asset. It is never rendered by the daemon. Do not add bird geometry to any renderer. The app icon, `assets/app-icon.png`, is that logo on a dark tile drawn to Apple's icon grid, because macOS 26 shrinks any icon not drawn to its shape onto a grey plate. It is generated from `assets/logo.png` by `just app-icon` and committed, since the script needs Xcode's `swift` and neither bundle builder may assume that.

**Mark geometry is computed in core, not per platform.** `arin-core/src/arrow.rs` builds an arrow and `arin-core/src/sketch.rs` builds a sketched highlight's loop, both as ordinary polylines a renderer strokes exactly as it strokes a freehand path. Three renderers would otherwise hold three opinions about what an arrow or a circled region looks like, and the two nobody was looking at would drift. A renderer that finds itself deciding what a shape is has been handed the wrong thing.

So is the timing of a mark drawn on, in `arin-core/src/reveal.rs`, and handwriting, in `arin-core/src/hand/`: the strokes of each letter, their order, the ink around them, and where a caption goes. A renderer receives timed strokes and decides only what ink looks like and how a timeline plays.

Anything roughened is computed once and stored, never regenerated per frame. Marks are redrawn whenever the content under them scrolls, so a shape that re-rolled its wobble on each redraw would shimmer for as long as the page kept moving. `sketch::encircle` is a pure function of the region for the same reason, and takes its seed from the rect rather than carrying one.

Orb state vocabulary. The client never requests these. They follow from daemon state.

| State | Rendering |
|---|---|
| Idle | Slow pulse, sparse embers, parked |
| Thinking | Faster pulse, denser embers, stationary. Active while a resolve or stream is in flight. |
| Traveling | Stretch along velocity vector, trail particles spawn along the bezier arc |
| Pointing | Settled at target, brief bright flare, embers calm |
| Ending | Dims to faint core, embers stop, fade out |
| Writing | Shrunk below the featured size to a pen tip, embers off, rides the stroke being drawn |

A circle has no facing, so travel reads through stretch, never rotation.

### Rendering rules

1. Glow requires radial falloff. On macOS use CAGradientLayer or a layer with a blur. In wgpu it is a short fragment shader. Do not try to fake it with stacked flat circles.
2. The overlay is 100 percent click through. There are no buttons in it. Clear is a menu bar item and a global hotkey. The marker is the one exception, and it is the user's rather than a client's: switched on from the menu bar or with Cmd+Shift+M, it makes the overlay take the mouse so the person can draw on it, and drops the panel under the menu bar and the Dock so the way out stays reachable. Still no buttons, and still nothing synthesised. A window receiving a click is not a window posting one, and `just draw-only` stays clean. The screenshot selector is not the overlay. It is a set of panels of its own above it, opened by the person from the menu bar, and its bar holds the only buttons Arin ever puts on screen. It closes before the picture is taken.
3. Below 20 logical points, embers stop spawning and the halo tightens. The menu bar icon is the same primitive with features disabled, not a separate asset.
4. macOS menu bar needs a template image, monochrome, system tinted. Use the template asset, not the colour orb: a blue orb in the menu bar looks wrong in dark mode.

### Color

| Token | Hex | Use |
|---|---|---|
| deep | `#1E3A8A` | halo, outer ring |
| mid | `#3B82F6` | ring |
| core | `#A9DCFF` | inner core |
| spark | `#7FE3FF` | embers |
| annotation default | `#FFB020` | marks, amber |
| annotation fallback | magenta family | when content is already warm |

**Reservation rule: blue belongs to Arin.** The contrast picker chooses annotation colors per target region by sampling luminance, and it must exclude the blue family entirely. Without that exclusion a mark on a dark screen visually merges with the orb.

---

## Decisions already made

Do not relitigate these without asking.

| Area | Decision |
|---|---|
| Language | Rust core plus native platform crates. Chosen for the portable 80 percent, accepting a slower Mac layer via objc2. |
| Platform order | macOS, then Linux KDE and wlroots, then Windows. GNOME is out of scope: it does not support layer shell. |
| What v1 is | A Mac app. Linux and Windows are v2. One platform a stranger can install and use, shipped, beats three platforms none of which has met one. The crate scaffolds, the trait seams, and the Linux CI job all stay, so the ports stay cheap to pick up. Rule 1 under hard dependency rules is what protects that, and it is not relaxed because the ports moved. |
| Teaching mode | Freeze frame. Capture once, annotate, valid until scroll. |
| Scroll detection | Screenshot diff on a 500ms tick during active sessions only. Keeps permissions at Screen Recording alone, no Accessibility TCC. |
| Scroll response | Follow the content where the movement can be measured, invalidate where it cannot. Never guess: a mark that vanishes is a failure the client can see, and a mark confidently pointing at the wrong thing is one it cannot. A measured movement is checked against the pixels that changed before any mark moves, in `signature::borne_out`, because two unrelated pictures always have some best offset between them. A mark measured as still while the pixels under it changed gets a second look from `signature::shift_of_changes`, since whatever stood still beside it can outvote the page. A hover, a selection or typing is not a movement and not a replacement: `signature::changed_in_place` leaves the mark up when the change is local to it and the outlines under it survive. An unchanged pair of frames never counts as evidence for that, because the watcher skips comparisons just after a draw. None of this has to allow for the mark's own ink, because the macOS capture leaves Arin's windows out of the frame. A mark dropped with no movement to explain it goes as `content_changed`, never `scroll`. |
| Annotation lifetime | Session scoped. Cleared the moment `session_end` arrives or the socket drops, so a client that crashes leaves nothing on screen. |
| Clear affordance | Menu bar item plus global hotkey. No overlay button. |
| Marker | The person can draw on the overlay themselves, and their strokes are not annotations. No session, no anchor, nothing on the wire: the daemon never learns they exist, so a client cannot move, expire, or clear them, and the scroll watcher leaves them where they were drawn. A right click while the marker is on wipes them, Clear takes them along with everything else on the overlay, and switching the marker off leaves them up. Colour is the palette's first choice, handed to the renderer by the binary, so the marker matches the marks around it without the renderer holding an opinion. Lives entirely in `arin-mac`: `marker.rs` for the ink, `panel.rs` for taking the mouse. |
| Screenshot | The person can take a picture of an area of any display, from **Screenshot** in the menu bar. Like the marker it is theirs: nothing on the wire starts it or receives the image, so it is Arin's Screen Recording grant used on the person's own behalf and never a way for a client to read the screen around the grounding gate. The selector is one panel per display above the overlay, non activating but able to become key so Return and Escape reach its bar. The picture includes the overlay, marks, orb and marker ink, because those are on the screen, and leaves the selector out. One display per picture, because a capture comes from one display's pixels and two displays can differ in scale. Saved as a PNG where macOS keeps screenshots, read from `com.apple.screencapture`, the Desktop otherwise. The Desktop is a protected folder, so the first save there raises macOS's own Files and Folders prompt. That is a grant to write a file the person asked for, and no client can use it. Lives entirely in `arin-mac`, in `screenshot/`. |
| Grounding | CUA class models only. Raw coordinates from the client in 0.1. Resolver plugin registry from 0.3. |
| Grounding shape | Ask a vision model where something is and constrain the answer to a schema, rather than handing it the computer use tool and reading the coordinate out of a click it wants to make. A tool call carries no confidence, and Arin does not actuate, so a request shaped like "click this" asks for something that will never happen. |
| Resolver consent | Off unless named. An API key in the environment is not consent, so no adapter is selected by inference, and a daemon told to use a remote one says so at startup, and again at the moment a screenshot goes out. |
| Capability split | Drawing is open to any peer that passes the uid check. Grounding is gated behind the user saying yes. Arin holds the Screen Recording grant and a client does not, so grounding lets a client read the screen through Arin's permission, and that is the only capability Arin actually holds: a same-uid process could open its own always-on-top window and draw on it, so gating drawing costs a setup step and buys nothing. Enforced on the query form of `point` and `highlight`, never on the handshake, so `session_start` is unchanged. |
| Grounding consent | Granted for a window of time, not to a client, because there is nothing trustworthy to grant it to. It is also the only shape the CLI survives, since every command there is a new session and per-session approval would mean a prompt per command. A control people turn off is worse than a weaker one they leave on. The cost is that a grant covers every same-uid peer, which is why identity is deferred rather than dropped. |
| Asking with nobody there | No. A daemon with no `Approver` refuses under `ask` rather than assuming yes: a gate that opens when nobody is watching is not a gate. An unattended daemon says `--grounding-consent always` out loud. |
| Displays changing | Panels are rebuilt on the platform's own screen change notification, and the daemon reconciles against the new arrangement: marks on a display that went, or now outside one that shrank, are dropped with `display_change`, and what survives is redrawn. A renderer cannot repopulate an overlay it just rebuilt, because the annotations live in core and it has never been told what they are. |
| One orb | One for the whole system, not one per display. Arin is a single agent, so it has a single presence and points at one thing at a time. It is re-parented between overlay windows rather than existing once per screen, so "there is one orb" is a fact about the layer tree instead of a discipline every renderer has to keep. A platform renderer that gives each display its own orb is wrong, and it is the shape the macOS one had until it was fixed. `crates/arin-mac/src/flight.rs` is the reference for cutting a flight across a screen boundary. |
| Crossing a screen | The flight is computed once in the desktop's global space and cut into one segment per window it crosses, because a window cannot draw outside its own display. Each segment is drawn by its own window at its own backing scale, which is what keeps the orb sharp on a mixed DPI arrangement. A single window spanning every display would make the geometry trivial and has one backing scale for all of them, so the orb would render soft on whichever display did not win. |
| Pacing a flight | The easing is carried by how the sampled positions are spaced along the arc, not by a timing function. Core Animation gives each adjacent pair of samples an equal slice of time, so spacing them is what sets the speed, and a flight drawn in three segments still accelerates once. A timing function per segment would ease within each one and the orb would surge at every screen boundary. |
| Who captures | The daemon, never the adapter. A resolver declares how much detail it needs through `Resolver::detail` and is handed a frame, so an adapter never touches the screen and a fake one in a test never has to. |
| How a mark looks | The daemon's, never the client's. `--style sketch\|ruled` sits with `--color` and `--palette` in `Config`, and no message can override it. The split is the one `TextboxStyle` already documents: `note` against `guide` is on the wire because it says what a box is *for*, which only the client knows, while sketch against ruled is how it is drawn, which is the same kind of decision as colour. Adding a wire field later is additive and stays available if agents turn out to need one. |
| Sketch as the default | A highlight is circled by hand unless `--style ruled` says otherwise. Arrows already bow because that is how a person draws one, text boxes are set in Chalkboard SE because Arin is the chalk, and the ruled rectangle was the one mark that did not follow. Changed in 0.x deliberately, which is when a default can still move. |
| Textboxes | Display only through all of 0.x. No input widgets. |
| Drawing on | Under the sketch style, paths, arrows and circled regions are drawn on stroke by stroke with the orb as the pen, and short text is written by hand. Core computes each timeline once and anchors it to an `Instant`, so a redraw after a scroll resumes rather than replays. There is one pen, so marks queue for it, and one that would wait more than 3 s is drawn at once with its text typeset. That limit is provisional. A time to live counts from when the ink settles. |
| Writing by hand | Up to about 30 letters at 75 ms each, written straight onto the screen. Longer text, text no hand can write, and everything under `--style ruled` stays typeset. No model is involved: the letters come from fonts and recorded stroke data. |
| The hand | EMS Tech by default, an OFL single-line font compiled into core. `--hand` names another. Left out, the one handwriting family the person installed is used if there is exactly one, judged by PANOSE and the OS/2 class, never counting fonts the system shipped. Finding fonts is the platform's job, deciding is core's. |
| Other scripts | From stroke packs where open data records how characters are written (newstroke, KanjiVG, Make Me a Hanzi, AnimCJK), and from OFL handwriting fonts where none does. Both are data under their own licences, shipped beside the binary in both bundle builders and never compiled in. `just handwriting-data` rebuilds them from pinned sources. |
| Sequencing | Brain side. The daemon has no concept of step 2 of 7. |
| Audio | Never in the daemon. TTS belongs to the client. |
| Telemetry | None. |
| Publishing | Two crates on crates.io and no more: `arin-protocol`, the wire format, and `arin`, a facade re-exporting it so the plain name is taken and means something. Everything else carries `publish = false` permanently rather than provisionally. Publishing `arin-core` and the platform crates would put a semver obligation on the daemon's internals, in exchange for a shorter command than `cargo install --git` already provides. Revisit only with evidence that someone wants it. |
| Distribution | Nothing ships to a user before 0.5. Source only until then: `cargo install --path crates/arin-cli`, or `cargo install --git`. 0.5 is the GitHub releases and the brew tap, 0.6 adds the Nix flake and the nix-darwin module, and signing, notarization and self-updating are 0.8. Linux packages, `deb`, `rpm` and AUR, come with the Linux port in v2 rather than before it. |
| Two bundle builders | `packaging/macos/bundle.sh` and `packaging/nix/package.nix` assemble `Arin.app` separately, because the script needs `sips`, `lipo`, `codesign` and `rustup` and a Nix build may assume none of them. They are held together by sharing `Info.plist`, the launch agent template, and `assets/app-icon.png`, and by CI checking the bundle either one produces. A change to what the bundle contains has to land in both. |
| Updating | `arin update` stays on the installed major version, `arin upgrade` takes the newest release, and major is the first number on 0.x as well, so 0.7 to 0.8 is an `update`. Arin never downloads a build and never replaces itself: builds are unsigned, and replacing a running app with no signature to check is a code execution path, so downloading waits for the certificate. What it may do, when someone runs the command, is hand over to the package manager that owns the install, and Homebrew is the only one. The dmg, Nix, `cargo install` and anything it cannot place change nothing, print what to do, and exit non-zero. Nix could be run and is not: a store path does not say what holds it, and a profile follows `main`, so it cannot be held to a major version. Every route gets only its newest release, so `update` holds back once a new major is out, and `releases/latest` is the one request either command makes. The module doc in `arin-cli/src/update.rs` has the reasoning. |
| `cargo install arin` | Does not work, on purpose. `arin` is a library, so Cargo answers that there is nothing to install. That error is the first thing anyone guessing the command will see, so the crate README leads with `brew install --cask arin` and says outright that the application is not distributed through Cargo. Building from source is `cargo install --git https://github.com/anistark/arin arin-cli`. |
| One binary | `arin` and nothing else. MCP is `arin mcp` rather than a second executable, because an agent's MCP config is written once and outlives several updates: two binaries means two paths to keep on `PATH` and two versions to keep in step, and a stale one fails in ways that look like Arin being broken. Crates stay split as they are. It is the shipped executables that are collapsed, not the code. |
| Running the daemon | `arin -d` starts it, `arin daemon` is the long spelling, and both run in the foreground. Backgrounding is the shell's job or launchd's, not a hand rolled daemonizer: Screen Recording permission is bound to binary identity and a forked child is a good way to lose it quietly. Starting at login is a launchd agent. `-d` is a top level flag and never a modifier on `point` or `highlight`, which connect, send, and exit. |
| Managing the login agent | `arin service enable\|disable\|status\|restart`, in the binary rather than in `launch-agent.sh`, because the script had to be told where `Arin.app` was and a process can find its own bundle. That argument was the whole bug surface: the documented Homebrew line omitted it and the script fell back to `/Applications/Arin.app`, which is a different build on a machine with both. Not spelled `start`, which would blur the line `-d` draws between running now and running at login. The plist is still generated from `packaging/macos/dev.anirudha.arin.plist` rather than built in Rust, so the agent has one description. `enable` rewrites a Homebrew keg path to the `opt` alias, since the versioned one dies at the next upgrade, and refuses outright when nix-darwin is managing the same label. It also retires agents installed under an earlier identifier, listed in `arin_core::LEGACY_BUNDLE_IDS`, so an upgrade never leaves two agents starting two daemons. |
| Bundle identifier | `dev.anirudha.arin`, held once as `arin_core::BUNDLE_ID` and declared again in `Info.plist`, with a test keeping the two in step. It is also the launch agent's label. It replaced `com.anistark.arin` after 0.6.1, ahead of signing in 0.8, because TCC files the Screen Recording grant under it and each change costs every existing install that grant. Treat it as fixed from here. A retired identifier also leaves its own Screen Recording row behind, so the macOS daemon runs `tccutil reset ScreenCapture` for each one in `arin_core::LEGACY_BUNDLE_IDS` at startup (`arin-mac/src/permission/legacy.rs`). The daemon does it rather than a Homebrew hook because Homebrew 7 sandboxes both `post_install` and `postflight_steps`, and the sandbox refuses `tccutil`. |
| Launching from the GUI | An app bundle with `LSUIElement` set, wrapping the same binary with the daemon flag. Menu bar only, no Dock icon. This is also what makes the permission grant stick, which is why it lands with signing rather than before it. |

---

## Still open

Do not assume answers. Ask before building past these.

1. **What identifies a client.** The security model is settled: drawing is open to any peer that passes the uid check, grounding is gated behind the user's consent, and permission is granted for a window of time. What is not settled is who it is granted *to*. `client_name` is self declared and a hostile client claims to be `claude-code`, so a grant currently covers every same-uid peer rather than the one that asked. Closing that needs a peer pid, which is platform specific work in a crate that has no platform code, and a pid is recyclable so it is not a boundary on its own. Needed before 1.0 only if per-client permission is wanted then.
2. Whether `ack` should stream progress for slow resolves, or clients should poll.

---

## Conventions

- Biweekly 0.x cycles. SemVer. Nothing is tagged before `v1.0.0`, which is the repo's first tag: 0.x versions are cycle boundaries, not releases, and the 0.x line ships from `main`.
- Protocol changes are additive within a major version. Reserved fields exist so this stays true.
- Tests: golden JSON tests for protocol and core, runnable headless with no display.
- Name is kept shallow in code. Binary name and crate prefix reference a single const. Socket path is config driven. A rename should be a day of work, not a migration.
- Errors map to exactly one wire error code, so a client never has to parse message text to know what happened.

## Code

- **Always check for existing libraries and tools that solve something before jumping to write an entire module for it.** Search crates.io first, prefer a well-maintained dependency over a homegrown module. Justify any hand-rolled implementation in the PR or commit description.
- **If something can be modularised or re-used, do that.** Shared logic goes in the appropriate crate, not copy-pasted across crates. Respect crate boundaries: modularity here means crate interfaces, not utils dumping grounds.
- **Avoid over-commenting.** Only useful doc-strings and `TODO`s and `NOTE`s as needed. No comments that narrate what the next line does, restate the diff, or justify a change to a reviewer.
- **Keep section comments plain.** `// fakes`, not `// --- fakes ---------------`. No ASCII rules, box drawing, or padding to a column.
- **Follow good variable and function naming conventions.** Standard Rust style: `snake_case` items, `CamelCase` types, names that say what a thing is or does, with no abbreviations that need decoding.

## Git

- **Never commit unless explicitly asked. Always use the `/commit-msg` skill to commit and stick to its instructions.**
- **Follow open source branch naming conventions, and open a branch when starting work on a module or feature.** `feat/<topic>`, `fix/<topic>`, `docs/<topic>`, `refactor/<topic>`, `chore/<topic>`, for example `feat/mac-overlay-panel`. Never work directly on `main`.
- **Keep the workspace [CHANGELOG.md](CHANGELOG.md) updated.** Follow [SemVer](https://semver.org) and [Keep a Changelog](https://keepachangelog.com) conventions: notable changes land under `[Unreleased]` in the same branch as the change. Since nothing is tagged before 1.0, that section keeps accumulating across the whole 0.x line and rolls into a `[1.0.0]` heading at the freeze. 1.0 is the protocol freeze, after which protocol changes are additive only.
- **A version section opens with what changed for a user, above the first `###` heading.** A handful of bullets, no heading of its own: it is the default thing to read, so labelling it would be labelling the obvious. The `### Added`, `### Changed` and `### Fixed` sections carry on below it exactly as before, and are the full record.
- **What goes in that opening block**: a new or changed command, flag, MCP tool or menu item, behaviour a user would notice, something that used to be broken for them and now works, or a limit worth knowing before they hit it. Name the command or flag and say what it does, including when it is off by default.
- **When a version has nothing user-facing, leave the block out.** Go straight from the heading to `### Fixed` or whatever comes first. Do not write a line saying there is nothing to report: an absent block already says it, and a placeholder is one more thing to read past.
- **Keep the two at the length each is for.** The opening block is one or two sentences per item and does not repeat itself below. The sections under it keep the reasoning, the measurements and the internals, and are the only place build, CI and refactor work is written down at all.
- **Do not over-explain or oversell anywhere in the file.** State what changed. The detail sections carry reasoning because that is what they are for, not because every entry needs a case made for it.
- **Do not restructure the `## [version] - date` headings.** `just gh-release` reads release notes out of this file and the docs site builds its changelog page from it, and both parse that exact form.

## Docs

- **`docs/` holds public-facing docs only**: anything a user of the repo should read, such as the wire protocol once it is published, or an operating guide. **Everything else, meaning planning, drafts, research, and internal notes, goes in `plan/`**, which is gitignored and not part of the published repo. Never create internal scratch docs inside the repo proper.

## Writing

- **No em-dashes or semicolons in prose.** Applies to documentation, comments, commit messages, and any other written content. Use a full stop, a comma, or a colon instead. Rewriting the sentence is usually better than substituting punctuation.
- This is about prose only. Rust statement semicolons are syntax, and a semicolon inside a code sample or an identifier is not prose.

## Gotchas

- **Never run `xcodebuild` from a terminal for the Mac app.** It invalidates TCC permissions and you will spend an hour wondering why Screen Recording stopped working. Build through Xcode.
- **Always `codesign` the bundle, with a certificate or ad-hoc.** Skipping it does not leave the bundle unsigned. The linker ad-hoc signs the Mach-O on Apple silicon whatever you do, so the binary claims sealed resources over a bundle that has none, `codesign --verify` fails, and the signing identifier is the linker's `arin-<hash>` rather than `dev.anirudha.arin`. TCC will not keep a Screen Recording grant against that, so the permission reads as missing no matter how many times it is switched on. Ad-hoc buys nothing from Gatekeeper, which is not the same as buying nothing.
- **A permission check run from a terminal answers for the terminal.** macOS attributes TCC to the responsible process, so `arin permissions` in a shell reports the terminal's grant wearing Arin's name. The only honest source for what the daemon can do is the daemon's own log, which is why `arin permissions` points at it rather than guessing.
- **macOS asks again at every request while its Screen Recording row belongs to another build.** There is one row per bundle identifier, pinned to the `cdhash` it was granted to, so after an upgrade or beside a `just bundle` build the row reads as on and tccd refuses the running build without recording an answer for it. That is why the startup flow asks once per build and no more. `CGRequestScreenCaptureAccess` cannot say whether a dialog appeared either: it returns in milliseconds and another process shows the dialog afterwards. tccd's log is the ground truth, with `log show --predicate 'subsystem == "com.apple.TCC"'`.
- Grounding accuracy for CUA models sits around 85 to 95 percent. Confidence drives the render: high confidence gets an arrow, low confidence gets a region highlight. A slightly large highlight looks intentional. A confident arrow pointing at the wrong button looks broken.
- Unix socket paths max out around 104 bytes including the terminator. Long temp directories blow through that, and the raw OS error says nothing useful, so the server checks the length itself.
- Reference implementations worth reading before writing platform code: Clicky (MIT, Swift) for the NSPanel overlay recipe and bezier flight, wayscriber (MIT, Rust) for the entire layer shell approach, wlr-draw for a daemon plus control socket on wlroots.
