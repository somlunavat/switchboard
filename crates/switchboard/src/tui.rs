//! `switchboard ui`: a live terminal dashboard of agents, tasks, mail and
//! leases, with the few actions a human needs while agents run.
//!
//! The state and key handling in [`App`] are pure, so they are tested
//! without a terminal; [`run`] does the IO.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use anyhow::Result;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph, Row, Table, TableState, Wrap};
use ratatui::{DefaultTerminal, Frame};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use switchboard_core::model::{
    Agent, AgentStatus, Event as LogEvent, InboxEntry, Kind, Lease, Message, Status, Task,
    TaskStatus,
};
use switchboard_core::utc_hhmm;

use crate::cli::ago;
use crate::client::{Client, Refused};

const REFRESH: Duration = Duration::from_secs(1);
const FLASH_FOR: Duration = Duration::from_secs(6);

pub fn run(home: &Path, agent: &str) -> Result<()> {
    let mut conn = Conn {
        home: home.to_owned(),
        agent: agent.to_owned(),
        client: Some(Client::connect(home, agent)?),
    };
    let mut app = App::new(agent);
    app.refresh(&mut conn);
    let mut terminal = ratatui::try_init()?;
    let result = event_loop(&mut terminal, &mut app, &mut conn);
    ratatui::restore();
    result
}

fn event_loop(terminal: &mut DefaultTerminal, app: &mut App, conn: &mut Conn) -> Result<()> {
    let (tx, rx): (Sender<String>, Receiver<String>) = mpsc::channel();
    let mut refreshed = Instant::now();
    loop {
        terminal.draw(|f| app.render(f))?;
        if event::poll(REFRESH.saturating_sub(refreshed.elapsed()))?
            && let Event::Key(key) = event::read()?
            && key.kind == KeyEventKind::Press
            && let Some(action) = app.key(key)
        {
            if let Action::Quit = action {
                return Ok(());
            }
            app.apply(action, conn, &tx);
            app.refresh(conn);
            refreshed = Instant::now();
        }
        // Results from background spawns.
        while let Ok(msg) = rx.try_recv() {
            app.flash(msg);
            app.refresh(conn);
            refreshed = Instant::now();
        }
        if refreshed.elapsed() >= REFRESH {
            app.refresh(conn);
            refreshed = Instant::now();
        }
    }
}

/// A daemon connection that reattaches after the daemon restarts, but never
/// starts one: a dashboard left open must not revive a daemon you stopped.
struct Conn {
    home: PathBuf,
    agent: String,
    client: Option<Client>,
}

impl Conn {
    fn get<T: DeserializeOwned>(&mut self, op: &str, args: Value) -> Result<T> {
        let client = match &mut self.client {
            Some(c) => c,
            None => self.client.insert(Client::attach(&self.home, &self.agent)?),
        };
        let r = client.get(op, args);
        if let Err(e) = &r
            && e.downcast_ref::<Refused>().is_none()
        {
            self.client = None;
        }
        r
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pane {
    Agents,
    Tasks,
    Inbox,
    Leases,
}

const PANES: [Pane; 4] = [Pane::Agents, Pane::Tasks, Pane::Inbox, Pane::Leases];

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Quit,
    Refresh,
    OpenMessage(i64),
    OpenTask(i64),
    Ack(i64),
    Reply(i64, String),
    FileTask(String),
    Spawn(i64),
    Diff(String),
    Attach(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Submit {
    Reply(i64),
    FileTask,
}

enum Mode {
    Normal,
    Help,
    Detail {
        title: String,
        lines: Vec<Line<'static>>,
        scroll: u16,
        /// Set when showing a message, so it can be replied to or acked.
        message: Option<i64>,
    },
    Input {
        prompt: String,
        buf: String,
        submit: Submit,
    },
}

struct App {
    me: String,
    now: i64,
    agents: Vec<Agent>,
    tasks: Vec<Task>,
    inbox: Vec<InboxEntry>,
    leases: Vec<Lease>,
    events: Vec<LogEvent>,
    /// Each working agent's latest text or tool call, from its log.
    activity: HashMap<String, String>,
    /// What each agent has used so far, from its log.
    spend: HashMap<String, crate::activity::Usage>,
    /// The plan's usage windows, from the newest report in any log.
    window: Option<String>,
    meter: crate::activity::Meter,
    focus: Pane,
    selected: [usize; 4],
    mode: Mode,
    flash: Option<(String, Instant)>,
    offline: Option<String>,
}

impl App {
    fn new(me: &str) -> Self {
        Self {
            me: me.to_owned(),
            now: 0,
            agents: Vec::new(),
            tasks: Vec::new(),
            inbox: Vec::new(),
            leases: Vec::new(),
            events: Vec::new(),
            activity: HashMap::new(),
            spend: HashMap::new(),
            window: None,
            meter: crate::activity::Meter::default(),
            focus: Pane::Agents,
            selected: [0; 4],
            mode: Mode::Normal,
            flash: None,
            offline: None,
        }
    }

    fn load(&mut self, s: Status, inbox: Vec<InboxEntry>) {
        self.now = s.now;
        self.agents = s.agents;
        self.tasks = s.tasks;
        self.leases = s.leases;
        self.events = s.events;
        self.inbox = inbox;
        // What waits on the human first, newest first within each group.
        self.inbox
            .sort_by_key(|m| (!waits_on_you(m.kind), std::cmp::Reverse(m.created_at)));
        for p in PANES {
            let len = self.len(p);
            let sel = &mut self.selected[p as usize];
            *sel = (*sel).min(len.saturating_sub(1));
        }
    }

    fn refresh(&mut self, conn: &mut Conn) {
        let snapshot = conn.get::<Status>("status", Value::Null).and_then(|s| {
            let inbox = conn.get("inbox", json!({ "mark_read": false }))?;
            Ok((s, inbox))
        });
        match snapshot {
            Ok((s, inbox)) => {
                self.load(s, inbox);
                self.activity = self
                    .agents
                    .iter()
                    .filter(|a| matches!(a.status, AgentStatus::Active | AgentStatus::Idle))
                    .filter_map(|a| {
                        let log = crate::harness::log_path(&conn.home, &a.name);
                        let doing = crate::activity::latest(&log, a.worktree_path.as_deref())?;
                        Some((a.name.clone(), doing))
                    })
                    .collect();
                let meter = &mut self.meter;
                let usages: Vec<(String, std::time::SystemTime, crate::activity::Usage)> = self
                    .agents
                    .iter()
                    .map(|a| {
                        let log = crate::harness::log_path(&conn.home, &a.name);
                        let at = std::fs::metadata(&log)
                            .and_then(|m| m.modified())
                            .unwrap_or(std::time::UNIX_EPOCH);
                        (a.name.clone(), at, meter.usage(&log))
                    })
                    .collect();
                self.window = crate::activity::window(
                    &usages
                        .iter()
                        .map(|(_, at, u)| (*at, *u))
                        .collect::<Vec<_>>(),
                );
                self.spend = usages
                    .into_iter()
                    .filter(|(_, _, u)| u.runs > 0)
                    .map(|(n, _, u)| (n, u))
                    .collect();
                self.offline = None;
            }
            Err(e) => self.offline = Some(format!("{e:#}")),
        }
    }

    fn flash(&mut self, msg: impl Into<String>) {
        self.flash = Some((msg.into(), Instant::now()));
    }

    fn len(&self, p: Pane) -> usize {
        match p {
            Pane::Agents => self.agents.len(),
            Pane::Tasks => self.tasks.len(),
            Pane::Inbox => self.inbox.len(),
            Pane::Leases => self.leases.len(),
        }
    }

    fn sel(&self) -> usize {
        self.selected[self.focus as usize]
    }

    fn selected_task(&self) -> Option<&Task> {
        self.tasks.get(self.selected[Pane::Tasks as usize])
    }

    fn selected_mail(&self) -> Option<&InboxEntry> {
        self.inbox.get(self.selected[Pane::Inbox as usize])
    }

    fn input(&mut self, prompt: String, submit: Submit) {
        self.mode = Mode::Input {
            prompt,
            buf: String::new(),
            submit,
        };
    }

    /// Handle a key press, returning the IO it needs, if any.
    fn key(&mut self, key: KeyEvent) -> Option<Action> {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return Some(Action::Quit);
        }
        match &mut self.mode {
            Mode::Normal => self.key_normal(key.code),
            Mode::Help => {
                self.mode = Mode::Normal;
                None
            }
            Mode::Detail {
                scroll, message, ..
            } => match key.code {
                KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter => {
                    self.mode = Mode::Normal;
                    None
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    *scroll = scroll.saturating_add(1);
                    None
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    *scroll = scroll.saturating_sub(1);
                    None
                }
                KeyCode::Char('r') if message.is_some() => {
                    let id = message.unwrap();
                    self.input(format!("reply to #{id}"), Submit::Reply(id));
                    None
                }
                KeyCode::Char('a') if message.is_some() => {
                    let id = message.unwrap();
                    self.mode = Mode::Normal;
                    Some(Action::Ack(id))
                }
                _ => None,
            },
            Mode::Input { buf, submit, .. } => match key.code {
                KeyCode::Esc => {
                    self.mode = Mode::Normal;
                    None
                }
                KeyCode::Enter => {
                    let text = buf.trim().to_owned();
                    if text.is_empty() {
                        return None;
                    }
                    let action = match submit {
                        Submit::Reply(id) => Action::Reply(*id, text),
                        Submit::FileTask => Action::FileTask(text),
                    };
                    self.mode = Mode::Normal;
                    Some(action)
                }
                KeyCode::Backspace => {
                    buf.pop();
                    None
                }
                KeyCode::Char(c) => {
                    buf.push(c);
                    None
                }
                _ => None,
            },
        }
    }

    fn key_normal(&mut self, code: KeyCode) -> Option<Action> {
        let focus = self.focus as usize;
        match code {
            KeyCode::Char('q') | KeyCode::Esc => return Some(Action::Quit),
            KeyCode::Char('?') => self.mode = Mode::Help,
            KeyCode::Char('g') => return Some(Action::Refresh),
            KeyCode::Tab => self.focus = PANES[(focus + 1) % PANES.len()],
            KeyCode::BackTab => self.focus = PANES[(focus + PANES.len() - 1) % PANES.len()],
            KeyCode::Char(c @ '1'..='4') => self.focus = PANES[c as usize - '1' as usize],
            KeyCode::Down | KeyCode::Char('j') => {
                let last = self.len(self.focus).saturating_sub(1);
                self.selected[focus] = (self.selected[focus] + 1).min(last);
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.selected[focus] = self.selected[focus].saturating_sub(1);
            }
            KeyCode::Char('n') => self.input("new task".into(), Submit::FileTask),
            KeyCode::Enter => match self.focus {
                Pane::Agents => {
                    if let Some(a) = self.agents.get(self.sel()) {
                        self.mode = Mode::Detail {
                            title: a.name.clone(),
                            lines: self.agent_lines(a),
                            scroll: 0,
                            message: None,
                        };
                    }
                }
                Pane::Tasks => return self.selected_task().map(|t| Action::OpenTask(t.id)),
                Pane::Inbox => return self.selected_mail().map(|m| Action::OpenMessage(m.id)),
                Pane::Leases => {}
            },
            KeyCode::Char('d') if self.focus == Pane::Agents => {
                return self
                    .agents
                    .get(self.sel())
                    .map(|a| Action::Diff(a.name.clone()));
            }
            KeyCode::Char('a') if self.focus == Pane::Agents => {
                return self
                    .agents
                    .get(self.sel())
                    .map(|a| Action::Attach(a.name.clone()));
            }
            KeyCode::Char('a') if self.focus == Pane::Inbox => {
                return self.selected_mail().map(|m| Action::Ack(m.id));
            }
            KeyCode::Char('r') if self.focus == Pane::Inbox => {
                if let Some(id) = self.selected_mail().map(|m| m.id) {
                    self.input(format!("reply to #{id}"), Submit::Reply(id));
                }
            }
            KeyCode::Char('s') if self.focus == Pane::Tasks => match self.selected_task() {
                Some(t) if t.status == TaskStatus::Open => return Some(Action::Spawn(t.id)),
                Some(t) => {
                    let msg = format!(
                        "task #{} is {}; only open tasks can be spawned",
                        t.id, t.status
                    );
                    self.flash(msg);
                }
                None => {}
            },
            _ => {}
        }
        None
    }

    fn apply(&mut self, action: Action, conn: &mut Conn, tx: &Sender<String>) {
        let result = match action {
            Action::Quit | Action::Refresh => Ok(()),
            Action::OpenMessage(id) => conn
                .get::<Message>("read", json!({ "id": id }))
                .map(|m| self.show_message(&m)),
            Action::OpenTask(id) => conn
                .get::<Task>("task_show", json!({ "id": id }))
                .map(|t| self.show_task(&t)),
            Action::Ack(id) => conn
                .get::<Value>("ack", json!({ "id": id }))
                .map(|_| self.flash(format!("acked #{id}"))),
            Action::Reply(id, body) => conn
                .get::<Message>("reply", json!({ "id": id, "body": body }))
                .map(|m| self.flash(format!("replied to {} (#{})", m.to_agent, m.id))),
            Action::FileTask(title) => conn
                .get::<Task>("file_task", json!({ "title": title }))
                .map(|t| {
                    self.flash(format!("filed #{}; press s on it to spawn an agent", t.id));
                    self.focus = Pane::Tasks;
                }),
            Action::Spawn(id) => {
                self.flash(format!("spawning an agent on #{id}…"));
                spawn_agent(conn.home.clone(), id, tx.clone());
                Ok(())
            }
            Action::Diff(name) => self.show_diff(&name),
            Action::Attach(name) => {
                let home = conn.home.clone();
                crate::attach::attach(&home, &name, |op, a| conn.get(op, a)).map(|opened| {
                    match opened {
                        crate::attach::Opened::Print(line) => {
                            self.mode = Mode::Detail {
                                title: format!("attach {name}"),
                                lines: vec![
                                    Line::from("Run this in a terminal; quitting claude hands the agent back:"),
                                    Line::default(),
                                    Line::from(line),
                                ],
                                scroll: 0,
                                message: None,
                            };
                        }
                        other => self.flash(format!("{name}: {other}")),
                    }
                })
            }
        };
        if let Err(e) = result {
            self.flash(format!("{e:#}"));
        }
    }

    /// Everything the agent changed since its branch left the base,
    /// uncommitted work included.
    fn show_diff(&mut self, name: &str) -> Result<()> {
        let a = self
            .agents
            .iter()
            .find(|a| a.name == name)
            .ok_or_else(|| anyhow::anyhow!("no agent `{name}`"))?;
        let wt = a
            .worktree_path
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("{name} has no worktree"))?;
        let wt = Path::new(wt);
        let base = crate::config::Config::current()?.base_branch()?;
        let fork = crate::paths::git(Some(wt), &["merge-base", "HEAD", &base])?;
        let stat = crate::paths::git(Some(wt), &["diff", "--stat", &fork])?;
        let patch = crate::paths::git(Some(wt), &["diff", &fork])?;
        let untracked =
            crate::paths::git(Some(wt), &["ls-files", "--others", "--exclude-standard"])?;
        let mut lines: Vec<Line<'static>> = Vec::new();
        if stat.is_empty() && untracked.is_empty() {
            lines.push(Line::from(format!("no changes since {base}")).dim());
        }
        lines.extend(stat.lines().map(|l| Line::from(l.to_owned())));
        for f in untracked.lines() {
            lines.push(Line::from(format!(" {f} (new, untracked)")).green());
        }
        lines.push(Line::default());
        const MAX_LINES: usize = 3000;
        for l in patch.lines().take(MAX_LINES) {
            let line = Line::from(l.to_owned());
            lines.push(
                if l.starts_with("+++") || l.starts_with("---") || l.starts_with("diff ") {
                    line.bold()
                } else if l.starts_with('+') {
                    line.green()
                } else if l.starts_with('-') {
                    line.red()
                } else if l.starts_with("@@") {
                    line.cyan()
                } else {
                    line
                },
            );
        }
        if patch.lines().count() > MAX_LINES {
            lines.push(
                Line::from(format!(
                    "… cut at {MAX_LINES} lines; see git diff {fork} in {}",
                    wt.display()
                ))
                .dim(),
            );
        }
        self.mode = Mode::Detail {
            title: format!("{name}: changes since {base}"),
            lines,
            scroll: 0,
            message: None,
        };
        Ok(())
    }

    fn show_message(&mut self, m: &Message) {
        let mut lines = vec![Line::from(vec![
            Span::styled(m.kind.as_str(), kind_style(m.kind)),
            Span::raw(format!(
                "  from {} to {}, {}",
                m.from_agent,
                m.to_agent,
                ago(self.now, m.created_at)
            )),
        ])];
        if m.thread_id != m.id {
            lines.push(Line::from(format!("in thread #{}", m.thread_id)).dim());
        }
        if !m.refs.is_null() {
            lines.push(Line::from(format!("refs {}", m.refs)).dim());
        }
        lines.push(Line::default());
        lines.extend(m.body.lines().map(|l| Line::from(l.to_owned())));
        self.mode = Mode::Detail {
            title: format!("#{} {}", m.id, m.subject),
            lines,
            scroll: 0,
            message: Some(m.id),
        };
    }

    fn show_task(&mut self, t: &Task) {
        let mut lines = vec![Line::from(vec![
            Span::styled(t.status.as_str(), task_style(t.status)),
            Span::raw(format!(
                "  {}  filed by {}, updated {}",
                t.assignee.as_deref().unwrap_or("unassigned"),
                t.filed_by,
                ago(self.now, t.updated_at)
            )),
        ])];
        let mut field = |k: &str, v: String| lines.push(Line::from(format!("{k:<15}{v}")).dim());
        if let Some(b) = &t.branch {
            field("branch", b.clone());
        }
        if !t.depends_on.is_empty() {
            let deps: Vec<String> = t.depends_on.iter().map(|d| format!("#{d}")).collect();
            field("after", deps.join(", "));
        }
        if let Some(p) = t.parent_id {
            field("parent", format!("#{p}"));
        }
        if let Some(d) = t.discovered_from {
            field("discovered in", format!("#{d}"));
        }
        if !t.body.is_empty() {
            lines.push(Line::default());
            lines.extend(t.body.lines().map(|l| Line::from(l.to_owned())));
        }
        self.mode = Mode::Detail {
            title: format!("#{} {}", t.id, t.title),
            lines,
            scroll: 0,
            message: None,
        };
    }

    fn agent_lines(&self, a: &Agent) -> Vec<Line<'static>> {
        let field = |k: &str, v: &str| Line::from(format!("{k:<10}{v}"));
        let mut lines = vec![
            Line::from(vec![
                Span::styled(a.state(), agent_style(a)),
                Span::raw(format!(
                    "  {}, seen {}",
                    a.harness,
                    ago(self.now, a.last_seen_at)
                )),
                Span::raw(a.paused_until.map_or(String::new(), |t| {
                    format!(" (usage limit, resumes {})", switchboard_core::utc_hhmm(t))
                })),
            ]),
            field("branch", a.branch.as_deref().unwrap_or("-")),
            field(
                "usage",
                &self
                    .spend
                    .get(&a.name)
                    .map_or("-".into(), crate::activity::usage_cell),
            ),
            field("worktree", a.worktree_path.as_deref().unwrap_or("-")),
            field("pid", &a.pid.map_or("-".into(), |p| p.to_string())),
            field("session", a.session_id.as_deref().unwrap_or("-")),
            field(
                "doing",
                self.activity.get(&a.name).map_or("-", String::as_str),
            ),
            Line::from(format!("  full log: switchboard logs {} -f", a.name)).dim(),
            Line::default(),
        ];
        let tasks: Vec<_> = self
            .tasks
            .iter()
            .filter(|t| t.assignee.as_deref() == Some(&a.name))
            .collect();
        lines.push(Line::from("tasks").bold());
        if tasks.is_empty() {
            lines.push(Line::from("  none").dim());
        }
        for t in tasks {
            lines.push(Line::from(format!("  #{} {} {}", t.id, t.status, t.title)));
        }
        lines.push(Line::from("locks").bold());
        let leases: Vec<_> = self.leases.iter().filter(|l| l.holder == a.name).collect();
        if leases.is_empty() {
            lines.push(Line::from("  none").dim());
        }
        for l in leases {
            lines.push(Line::from(format!(
                "  {} until {}",
                l.resource,
                utc_hhmm(l.expires_at)
            )));
        }
        lines
    }

    // ---- rendering ----------------------------------------------------------

    fn render(&self, f: &mut Frame) {
        let [header, top, middle, events, footer] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Fill(1),
            Constraint::Fill(1),
            Constraint::Length(8),
            Constraint::Length(1),
        ])
        .areas(f.area());
        let [agents, tasks] =
            Layout::horizontal([Constraint::Percentage(45), Constraint::Percentage(55)]).areas(top);
        let [inbox, leases] =
            Layout::horizontal([Constraint::Percentage(60), Constraint::Percentage(40)])
                .areas(middle);

        f.render_widget(self.header(), header);
        self.render_agents(f, agents);
        self.render_tasks(f, tasks);
        self.render_inbox(f, inbox);
        self.render_leases(f, leases);
        self.render_events(f, events);
        f.render_widget(self.footer(), footer);

        match &self.mode {
            Mode::Normal => {}
            Mode::Help => popup(f, "keys", help_lines(), 0, 60),
            Mode::Detail {
                title,
                lines,
                scroll,
                message,
            } => {
                let mut lines = lines.clone();
                lines.push(Line::default());
                lines.push(
                    Line::from(if message.is_some() {
                        "r reply · a ack · j/k scroll · esc close"
                    } else {
                        "j/k scroll · esc close"
                    })
                    .dim(),
                );
                popup(f, title, lines, *scroll, 80);
            }
            Mode::Input { prompt, buf, .. } => {
                let area = centered(f.area(), 60, 3);
                f.render_widget(Clear, area);
                f.render_widget(
                    Paragraph::new(format!("{buf}▏")).block(
                        Block::bordered()
                            .title(format!(" {prompt} "))
                            .title_bottom(Line::from(" enter send · esc cancel ").dim())
                            .border_style(Color::Cyan),
                    ),
                    area,
                );
            }
        }
    }

    fn header(&self) -> Line<'_> {
        let active = self
            .agents
            .iter()
            .filter(|a| a.status == AgentStatus::Active)
            .count();
        let waiting = self.inbox.iter().filter(|m| waits_on_you(m.kind)).count();
        let mut spans = vec![
            Span::styled(" switchboard ", Style::new().bold().reversed()),
            Span::raw(format!(
                "  {} agents ({active} active) · {} open tasks · {} mail · {} locks",
                self.agents.len(),
                self.tasks.len(),
                self.inbox.len(),
                self.leases.len()
            )),
        ];
        let tokens: u64 = self.spend.values().map(|u| u.tokens.total()).sum();
        if tokens > 0 {
            spans.push(Span::raw(format!(
                " · {} tok",
                crate::activity::short_count(tokens)
            )));
        }
        if let Some(w) = &self.window {
            spans.push(Span::raw(format!(" · plan {w}")));
        }
        if waiting > 0 {
            spans.push(Span::styled(
                format!("  {waiting} waiting on you"),
                Style::new().fg(Color::Yellow).bold(),
            ));
        }
        if self.me != switchboard_core::HUMAN {
            spans.push(Span::raw(format!("  as {}", self.me)).dim());
        }
        if let Some(e) = &self.offline {
            spans.push(Span::styled(format!("  offline: {e}"), Color::Red));
        }
        Line::from(spans)
    }

    fn footer(&self) -> Line<'_> {
        if let Some((msg, at)) = &self.flash
            && at.elapsed() < FLASH_FOR
        {
            return Line::from(format!(" {msg}")).yellow();
        }
        let hint = match self.focus {
            Pane::Agents => "enter details · d diff · a attach",
            Pane::Tasks => "enter details · s spawn agent",
            Pane::Inbox => "enter read · r reply · a ack",
            Pane::Leases => "",
        };
        Line::from(format!(
            " tab pane · j/k move · {hint} · n new task · ? help · q quit"
        ))
        .dim()
    }

    fn block(&self, pane: Pane, title: String) -> Block<'static> {
        let focused = self.focus == pane;
        Block::bordered()
            .title(Line::from(format!(" {} {title} ", pane as usize + 1)).bold())
            .border_style(if focused {
                Style::new().fg(Color::Cyan)
            } else {
                Style::new().fg(Color::DarkGray)
            })
    }

    fn table<'a>(
        &self,
        f: &mut Frame,
        area: Rect,
        pane: Pane,
        title: String,
        columns: &[(&'a str, Constraint)],
        rows: Vec<Row<'a>>,
    ) {
        let block = self.block(pane, title);
        if rows.is_empty() {
            f.render_widget(Paragraph::new(Line::from(" none").dim()).block(block), area);
            return;
        }
        let focused = self.focus == pane;
        let table = Table::new(rows, columns.iter().map(|c| c.1))
            .header(Row::new(columns.iter().map(|c| c.0)).style(Style::new().dim()))
            .block(block)
            .row_highlight_style(Style::new().add_modifier(Modifier::REVERSED));
        let mut state =
            TableState::default().with_selected(focused.then_some(self.selected[pane as usize]));
        f.render_stateful_widget(table, area, &mut state);
    }

    fn render_agents(&self, f: &mut Frame, area: Rect) {
        let rows = self
            .agents
            .iter()
            .map(|a| {
                let task = self
                    .tasks
                    .iter()
                    .find(|t| t.assignee.as_deref() == Some(&a.name))
                    .map_or(String::new(), |t| format!("#{}", t.id));
                Row::new(vec![
                    Span::raw(a.name.clone()),
                    Span::styled(a.state(), agent_style(a)),
                    Span::raw(task),
                    Span::raw(ago(self.now, a.last_seen_at)).dim(),
                    Span::raw(self.spend.get(&a.name).map_or(String::new(), |u| {
                        crate::activity::short_count(u.tokens.total())
                    })),
                    Span::raw(self.activity.get(&a.name).cloned().unwrap_or_default()),
                ])
            })
            .collect();
        self.table(
            f,
            area,
            Pane::Agents,
            "agents".into(),
            &[
                ("name", Constraint::Length(12)),
                ("status", Constraint::Length(7)),
                ("task", Constraint::Length(5)),
                ("seen", Constraint::Length(8)),
                ("tokens", Constraint::Length(6)),
                ("doing", Constraint::Fill(1)),
            ],
            rows,
        );
    }

    fn render_tasks(&self, f: &mut Frame, area: Rect) {
        let rows = self
            .tasks
            .iter()
            .map(|t| {
                let mut title = t.title.clone();
                if !t.depends_on.is_empty() {
                    let deps: Vec<String> = t.depends_on.iter().map(|d| format!("#{d}")).collect();
                    title.push_str(&format!("  (after {})", deps.join(", ")));
                }
                Row::new(vec![
                    Span::raw(format!("#{}", t.id)),
                    Span::styled(t.status.as_str(), task_style(t.status)),
                    Span::raw(t.assignee.clone().unwrap_or_default()),
                    Span::raw(title),
                ])
            })
            .collect();
        self.table(
            f,
            area,
            Pane::Tasks,
            "tasks".into(),
            &[
                ("id", Constraint::Length(5)),
                ("status", Constraint::Length(8)),
                ("assignee", Constraint::Length(12)),
                ("title", Constraint::Fill(1)),
            ],
            rows,
        );
    }

    fn render_inbox(&self, f: &mut Frame, area: Rect) {
        let rows = self
            .inbox
            .iter()
            .map(|m| {
                let flag = match (m.read, m.ack_required) {
                    (false, _) => "new",
                    (true, true) => "ack?",
                    (true, false) => "",
                };
                Row::new(vec![
                    Span::raw(format!("#{}", m.id)),
                    Span::raw(flag).bold(),
                    Span::raw(m.from.clone()),
                    Span::styled(m.kind.as_str(), kind_style(m.kind)),
                    Span::raw(m.subject.clone()),
                    Span::raw(ago(self.now, m.created_at)).dim(),
                ])
            })
            .collect();
        self.table(
            f,
            area,
            Pane::Inbox,
            format!("inbox ({})", self.me),
            &[
                ("id", Constraint::Length(5)),
                ("", Constraint::Length(4)),
                ("from", Constraint::Length(12)),
                ("kind", Constraint::Length(14)),
                ("subject", Constraint::Fill(1)),
                ("when", Constraint::Length(8)),
            ],
            rows,
        );
    }

    fn render_leases(&self, f: &mut Frame, area: Rect) {
        let rows = self
            .leases
            .iter()
            .map(|l| {
                Row::new(vec![
                    Span::raw(l.resource.clone()),
                    Span::raw(l.holder.clone()),
                    Span::raw(utc_hhmm(l.expires_at)).dim(),
                ])
            })
            .collect();
        self.table(
            f,
            area,
            Pane::Leases,
            "locks".into(),
            &[
                ("resource", Constraint::Fill(1)),
                ("holder", Constraint::Length(12)),
                ("until", Constraint::Length(9)),
            ],
            rows,
        );
    }

    fn render_events(&self, f: &mut Frame, area: Rect) {
        let lines: Vec<Line> = self
            .events
            .iter()
            .map(|e| {
                Line::from(vec![
                    Span::raw(format!("{:<8} ", ago(self.now, e.created_at))).dim(),
                    Span::raw(format!("{:<12} ", e.actor)),
                    Span::raw(format!("{:<16} ", e.kind)).bold(),
                    Span::raw(event_data(&e.data)).dim(),
                ])
            })
            .collect();
        let block = Block::bordered()
            .title(Line::from(" recent events ").bold())
            .border_style(Color::DarkGray);
        f.render_widget(Paragraph::new(lines).block(block), area);
    }
}

fn popup(f: &mut Frame, title: &str, lines: Vec<Line<'static>>, scroll: u16, w_pct: u16) {
    // Fit the content, wrapped to the popup's inner width, up to 80% of the
    // screen; longer content scrolls.
    let inner = (centered(f.area(), w_pct, 0).width.saturating_sub(2)).max(1) as usize;
    let wrapped: usize = lines.iter().map(|l| l.width().max(1).div_ceil(inner)).sum();
    let height = (wrapped as u16 + 2).min(f.area().height * 4 / 5);
    let area = centered(f.area(), w_pct, height);
    f.render_widget(Clear, area);
    f.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((scroll, 0))
            .block(
                Block::bordered()
                    .title(Line::from(format!(" {title} ")).bold())
                    .border_style(Color::Cyan),
            ),
        area,
    );
}

/// `{"id":3,"title":"x"}` as `id=3 title=x`: easier to scan than JSON.
fn event_data(data: &Value) -> String {
    match data {
        Value::Object(m) => m
            .iter()
            .map(|(k, v)| match v {
                Value::String(s) => format!("{k}={s}"),
                v => format!("{k}={v}"),
            })
            .collect::<Vec<_>>()
            .join(" "),
        Value::Null => String::new(),
        v => v.to_string(),
    }
}

fn centered(area: Rect, w_pct: u16, height: u16) -> Rect {
    let width = (area.width * w_pct / 100).max(20).min(area.width);
    let height = height.min(area.height);
    Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    }
}

/// Mail that needs the human to act: decisions, blockers, failures, questions.
fn waits_on_you(kind: Kind) -> bool {
    matches!(
        kind,
        Kind::NeedsDecision | Kind::Blocked | Kind::Failed | Kind::Question
    )
}

fn help_lines() -> Vec<Line<'static>> {
    [
        ("tab / 1-4", "switch pane"),
        ("j k / ↑ ↓", "move"),
        ("enter", "details: agent, task or message"),
        ("n", "file a new task"),
        ("s", "tasks: spawn an agent on the selected open task"),
        ("d", "agents: what the selected agent changed (diff)"),
        ("a", "agents: take over the agent in a terminal (attach)"),
        ("r", "inbox: reply to the selected message"),
        ("a", "inbox: ack the selected message"),
        ("g", "refresh now (also every second)"),
        ("q / esc", "quit"),
    ]
    .into_iter()
    .map(|(k, v)| Line::from(vec![Span::raw(format!("  {k:<12}")).bold(), Span::raw(v)]))
    .collect()
}

fn agent_style(a: &Agent) -> Style {
    if a.paused_until.is_some() {
        return Style::new().fg(Color::Magenta);
    }
    match a.status {
        AgentStatus::Active => Style::new().fg(Color::Green),
        AgentStatus::Idle => Style::new().fg(Color::Yellow),
        AgentStatus::Failed => Style::new().fg(Color::Red).bold(),
        AgentStatus::Done => Style::new().dim(),
    }
}

fn task_style(s: TaskStatus) -> Style {
    match s {
        TaskStatus::Open => Style::new().fg(Color::Cyan),
        TaskStatus::Claimed => Style::new().fg(Color::Green),
        TaskStatus::Blocked => Style::new().fg(Color::Red),
        TaskStatus::Done => Style::new().dim(),
    }
}

fn kind_style(k: Kind) -> Style {
    match k {
        Kind::Failed | Kind::Blocked => Style::new().fg(Color::Red).bold(),
        Kind::NeedsDecision | Kind::Question => Style::new().fg(Color::Yellow),
        Kind::Done => Style::new().fg(Color::Green),
        Kind::Info => Style::new(),
    }
}

/// Run `switchboard spawn <id>` in the background and report its first line
/// of output. Headless agents log to a file, so the output closes promptly.
fn spawn_agent(home: PathBuf, id: i64, tx: Sender<String>) {
    std::thread::spawn(move || {
        let out = std::env::current_exe().and_then(|exe| {
            Command::new(exe)
                .args(["spawn", &id.to_string()])
                .env("SWITCHBOARD_HOME", &home)
                .env_remove("SWITCHBOARD_AGENT")
                .stdin(Stdio::null())
                .output()
        });
        let msg = match out {
            Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout)
                .lines()
                .next()
                .unwrap_or("spawned")
                .to_owned(),
            Ok(o) => {
                let err = String::from_utf8_lossy(&o.stderr);
                format!(
                    "spawn failed: {}",
                    err.lines().last().unwrap_or("unknown error")
                )
            }
            Err(e) => format!("spawn failed: {e}"),
        };
        let _ = tx.send(msg);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn status() -> Status {
        serde_json::from_value(json!({
            "now": 1000,
            "agents": [
                { "id": 1, "created_at": 0, "name": "agent-1", "harness": "claude-code",
                  "branch": "switchboard/agent-1", "status": "active", "last_seen_at": 990, "pid": 42 },
                { "id": 2, "created_at": 0, "name": "agent-2", "harness": "claude-code",
                  "status": "failed", "last_seen_at": 400 }
            ],
            "tasks": [
                { "id": 3, "created_at": 0, "updated_at": 0, "title": "add multiply",
                  "status": "claimed", "assignee": "agent-1", "filed_by": "human" },
                { "id": 4, "created_at": 0, "updated_at": 0, "title": "write docs",
                  "status": "open", "filed_by": "human", "depends_on": [3] }
            ],
            "leases": [
                { "id": 1, "created_at": 0, "resource": "path:src/**", "holder": "agent-1",
                  "exclusive": true, "expires_at": 4600 }
            ],
            "human_unread": 1,
            "events": [
                { "id": 9, "created_at": 995, "actor": "agent-1", "kind": "task_claimed", "data": { "task": 3 } }
            ]
        }))
        .unwrap()
    }

    fn inbox() -> Vec<InboxEntry> {
        serde_json::from_value(json!([
            { "id": 7, "created_at": 980, "thread_id": 7, "from": "agent-1", "to": "human",
              "kind": "needs_decision", "subject": "which rounding mode?", "preview": "",
              "ack_required": true, "read": false },
            { "id": 8, "created_at": 990, "thread_id": 8, "from": "agent-2", "to": "human",
              "kind": "info", "subject": "tests pass", "preview": "",
              "ack_required": false, "read": false }
        ]))
        .unwrap()
    }

    fn app() -> App {
        let mut app = App::new("human");
        app.load(status(), inbox());
        app
    }

    #[test]
    fn decisions_come_first_and_agents_have_diff_and_attach() {
        let mut app = app();
        // The older decision sorts above the newer info message.
        assert_eq!(app.inbox.iter().map(|m| m.id).collect::<Vec<_>>(), [7, 8]);
        assert!(screen(&app).contains("1 waiting on you"));
        assert_eq!(
            press(&mut app, KeyCode::Char('d')),
            Some(Action::Diff("agent-1".into()))
        );
        assert_eq!(
            press(&mut app, KeyCode::Char('a')),
            Some(Action::Attach("agent-1".into()))
        );
        press(&mut app, KeyCode::Char('3'));
        assert_eq!(press(&mut app, KeyCode::Char('a')), Some(Action::Ack(7)));
    }

    fn press(app: &mut App, code: KeyCode) -> Option<Action> {
        app.key(KeyEvent::from(code))
    }

    fn screen(app: &App) -> String {
        let mut t = Terminal::new(TestBackend::new(140, 40)).unwrap();
        t.draw(|f| app.render(f)).unwrap();
        let buf = t.backend().buffer();
        buf.content()
            .chunks(buf.area.width as usize)
            .map(|row| row.iter().map(|c| c.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn renders_every_pane() {
        let mut app = app();
        app.activity
            .insert("agent-1".into(), "Edit src/calc.py".into());
        let s = screen(&app);
        for want in [
            "Edit src/calc.py",
            "2 agents (1 active)",
            "agent-1",
            "failed",
            "add multiply",
            "(after #3)",
            "which rounding mode?",
            "needs_decision",
            "path:src/**",
            "task_claimed",
            "task=3",
        ] {
            assert!(s.contains(want), "missing {want:?} in\n{s}");
        }
    }

    #[test]
    fn inbox_keys_ack_and_reply() {
        let mut app = app();
        press(&mut app, KeyCode::Char('3'));
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            Some(Action::OpenMessage(7))
        );
        assert_eq!(press(&mut app, KeyCode::Char('a')), Some(Action::Ack(7)));
        assert_eq!(press(&mut app, KeyCode::Char('r')), None);
        for c in "half up".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        assert!(screen(&app).contains("reply to #7"));
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            Some(Action::Reply(7, "half up".into()))
        );
        assert!(matches!(app.mode, Mode::Normal));
    }

    #[test]
    fn spawn_only_open_tasks() {
        let mut app = app();
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.focus, Pane::Tasks);
        assert_eq!(press(&mut app, KeyCode::Char('s')), None);
        assert!(app.flash.as_ref().unwrap().0.contains("claimed"));
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(press(&mut app, KeyCode::Char('s')), Some(Action::Spawn(4)));
        // Selection stops at the last row.
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(app.sel(), 1);
    }

    #[test]
    fn new_task_input_and_cancel() {
        let mut app = app();
        press(&mut app, KeyCode::Char('n'));
        press(&mut app, KeyCode::Char('x'));
        press(&mut app, KeyCode::Backspace);
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            None,
            "empty input is not sent"
        );
        for c in "fix it".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            Some(Action::FileTask("fix it".into()))
        );
        press(&mut app, KeyCode::Char('n'));
        press(&mut app, KeyCode::Esc);
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(press(&mut app, KeyCode::Char('q')), Some(Action::Quit));
    }

    #[test]
    fn agent_details_and_refresh_clamps_selection() {
        let mut app = app();
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(press(&mut app, KeyCode::Enter), None);
        let s = screen(&app);
        assert!(
            s.contains("pid") && s.contains("tasks") && s.contains("none"),
            "{s}"
        );
        press(&mut app, KeyCode::Esc);
        // agent-2 disappears: the selection follows instead of pointing past the end.
        let mut st = status();
        st.agents.truncate(1);
        app.load(st, Vec::new());
        assert_eq!(app.sel(), 0);
        assert!(screen(&app).contains(" none"));
    }
}
