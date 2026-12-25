//! Local, non-navigating WebKit view. Only fixed commands and project IDs
//! cross the bridge. The view cannot provide paths, executables or origins.
use crate::{
    pilot::Session,
    supervisor::{HOSTS, Supervisor},
    update,
    worktrees::{self, Controls},
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use tao::{
    dpi::LogicalSize,
    event::{Event, StartCause, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy},
    window::{Window, WindowBuilder},
};
use tokio::sync::mpsc;

#[derive(Debug)]
enum Ui {
    Reply(Value),
    Menu(String),
    MenuResult(Result<Vec<menu::Host>, String>),
    QuitFailed(String),
    Exit,
    Failure(String),
}

mod menu;

const POLL: &str = "if (document.getElementById('projectNote')) pollProjects()";

async fn close(sandbox: &mut Option<Session>) -> Result<()> {
    if let Some(s) = sandbox.take() {
        s.owner.lock().await.shutdown().await?;
    }
    Ok(())
}
async fn state(s: &Session, detail: Option<Value>) -> Result<Value> {
    let ctrl = s.owner.lock().await;
    let active: Vec<_> = (0..3).map(|i| ctrl.active(i)).collect();
    Ok(
        json!({"kind":"live","active":active,"instances":ctrl.snapshot(),"footprint":ctrl.bytes()?,
         "port":s.gateway.port,"detail":detail}),
    )
}

// Developer tests reuse the verified archives but create their own VM,
// network, volumes and socket, independent of the project manager.
fn test_archive() -> Option<std::path::PathBuf> {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let bridge = crate::projects::bridge().ok()?;
    let cache = cradle_engine::state::state_dir(&bridge, home.as_deref())
        .ok()?
        .join("cache");
    let cli = cache.join("dmx.tgz");
    (cli.is_file() && cache.join(cradle_engine::machine::GUEST_ARCHIVE).is_file()).then_some(cli)
}

async fn command(action: &str, sandbox: &mut Option<Session>) -> Result<Value> {
    match action {
        "run" | "containers" => {
            close(sandbox).await?;
            let report = if action == "run" {
                crate::proof(Supervisor::new()?).await?
            } else {
                crate::vm_proof(test_archive().as_deref()).await?
            };
            Ok(json!({"kind":"report","report":report}))
        }
        "all" => {
            if sandbox.is_none() {
                *sandbox = Some(Session::start(Supervisor::new()?).await?)
            }
            let s = sandbox.as_ref().unwrap();
            for i in 0..3 {
                s.check(i).await?;
            }
            state(s, None).await
        }
        "stop" => {
            close(sandbox).await?;
            Ok(json!({"kind":"stopped"}))
        }
        _ => {
            let (action, index) = action.split_once('-').context("Unknown action")?;
            let i: usize = index.parse()?;
            ensure!(i < HOSTS.len());
            let s = sandbox.as_ref().context("Open the sandbox first")?;
            let info = match action {
                "check" | "wake" => {
                    let marker = s.check(i).await?;
                    Some(
                        json!({"index":i,"url":format!("https://{}:{}",HOSTS[i],s.gateway.port),
                        "ids":crate::pilot::ids(&marker)?}),
                    )
                }
                "sleep" => {
                    s.owner.lock().await.sleep_now(i).await?;
                    None
                }
                _ => anyhow::bail!("Unknown action"),
            };
            state(s, info).await
        }
    }
}

async fn controller(
    mut commands: mpsc::Receiver<String>,
    menu_commands: Option<mpsc::Receiver<menu::Request>>,
    proxy: EventLoopProxy<Ui>,
    test: bool,
) -> Result<()> {
    if let Some(requests) = menu_commands {
        tokio::spawn(menu::run(requests, proxy.clone()));
    }
    let mut live = None;
    let controls = Controls::bind(test).await?;
    let mut projects = crate::projects::Projects::default();
    let mut last = Instant::now();
    let mut ticker = tokio::time::interval(Duration::from_secs(5));
    // A new version brings its own manager. Finish that before any command
    // reaches the old one. If it fails, retry once nothing is running.
    let mut pending_activation = false;
    if update::app().is_some() && !test {
        match crate::projects::activate().await {
            Ok(stopped) => projects.stopped = stopped > 0,
            Err(error) => {
                eprintln!("Could not replace the manager: {error:#}");
                pending_activation = true;
            }
        }
    }
    let mut retry = Instant::now();
    if update::enabled() && !test {
        tokio::spawn(async {
            // Offline Macs retry the next day. Only an explicit update check downloads a release.
            let mut day = tokio::time::interval(Duration::from_secs(86400));
            loop {
                day.tick().await;
                let _ = update::check().await;
            }
        });
    }
    loop {
        tokio::select! {
            stream=Controls::accept(&controls)=>{
                if worktrees::handle(stream?, || {
                    let _ = proxy.send_event(Ui::Menu("show".into()));
                }).await {break}
            }
            msg=commands.recv()=>{
                let Some(action)=msg else{break};
                if action=="hide"{if live.is_some(){close(&mut live).await?;let _=proxy.send_event(Ui::Reply(json!({"kind":"stopped"})));}continue}
                if action=="quit" {
                    match crate::projects::quit_all().await {
                        Ok(())=>break,
                        Err(error)=>{let _=proxy.send_event(Ui::QuitFailed(format!("Could not quit Cradle. {error}")));}
                    }
                    continue;
                }
                if action == "project-poll" {
                    // Read independently so an inventory scan cannot block a click
                    // or consume an outstanding configuration review.
                    let proxy = proxy.clone();
                    tokio::spawn(async move {
                        let snapshot = crate::projects::Projects::default().handle("list").await.ok();
                        let _ = proxy.send_event(Ui::Reply(json!({"kind":"project-poll","snapshot":snapshot})));
                    });
                    continue;
                }
                if let Some(target) = action.strip_prefix("boot-log-") {
                    let (proxy, target) = (proxy.clone(), target.to_owned());
                    tokio::spawn(async move {
                        let _ = proxy.send_event(Ui::Reply(crate::projects::boot_log(&target).await));
                    });
                    continue;
                }
                if let Some(cmd) = action.strip_prefix("project-"){
                    let reply=match projects.handle(cmd).await{
                        Ok(data) if data["kind"]=="exit"=>break,
                        Ok(data)=>data,
                        Err(e)=>json!({"kind":"project-error","error":format!("{e:#}")})
                    };
                    if proxy.send_event(Ui::Reply(reply)).is_err(){break}
                    continue;
                }
                if test && action.starts_with("test-end"){
                    println!("{action}");
                    ensure!(action=="test-end passed","{action}");
                    break
                }
                if action=="study"{
                    close(&mut live).await?;
                    let archive = test_archive();
                    let result=tokio::select!{
                        samples=crate::study::collect(archive.as_deref(),false,|n|{
                            let _=proxy.send_event(Ui::Reply(json!({"kind":"progress","samples":n})));
                        })=>Some(samples.and_then(|s|crate::study::summarize(&s))),
                        next=commands.recv()=>{
                            if next.is_none(){break}
                            if next.as_deref()==Some("quit"){
                                match crate::projects::quit_all().await {
                                    Ok(())=>break,
                                    Err(error)=>{let _=proxy.send_event(Ui::QuitFailed(format!("Could not quit Cradle. {error}")));continue}
                                }
                            }
                            None
                        }
                    };
                    let message=match result{
                         Some(Ok(memory))=>json!({"kind":"study","data":memory}),
                         Some(Err(err))=>json!({"kind":"error","error":format!("{err:#}")}),
                         None=>json!({"kind":"cancelled"}),
                    };
                    let _=proxy.send_event(Ui::Reply(message));
                    continue;
                }
                let initializing=live.is_none();
                let reply=match command(&action,&mut live).await{
                    Ok(r)=>r,
                    Err(e)=>{
                        close(&mut live).await?;
                        json!({"kind":"error","error":format!("{e:#}")})
                    }
                };
                if initializing{last=Instant::now();}
                if proxy.send_event(Ui::Reply(reply)).is_err(){break}
            }
            _=ticker.tick()=>{
                if pending_activation && retry.elapsed() >= Duration::from_secs(30) {
                    retry = Instant::now();
                    if let Ok(summary) = crate::projects::summary().await
                        && summary["projects"].as_array().is_some_and(|rows| rows.iter().all(|p|
                            matches!(p["state"].as_str(),Some("sleeping"|"stopped"|"failed"))
                            && p["held"] != true && p["requests"].as_u64().unwrap_or(0) == 0)) {
                        pending_activation = crate::projects::activate().await.is_err();
                    }
                }
                if let Some(s)=&live{
                    let elapsed=last.elapsed().as_secs();
                    last+=Duration::from_secs(elapsed);
                    let mut ctrl=s.owner.lock().await;
                    let before=ctrl.count();
                    ctrl.advance(elapsed).await?;
                    if ctrl.count()!=before{
                        drop(ctrl);
                        let mut value=state(s,None).await?;
                        value["automatic"]=json!(true);
                        let _=proxy.send_event(Ui::Reply(value));
                    }
                }
            }
        }
    }
    close(&mut live).await
}

fn make_view(
    window: &Window,
    bridge: mpsc::Sender<String>,
    test: bool,
) -> wry::Result<wry::WebView> {
    let html = include_str!("../ui/index.html")
        .replace(
            "/*MEMORY*/null",
            include_str!("../../../results/memory.json"),
        )
        .replace(
            "/*EXAMPLE*/null",
            include_str!("../../../results/native.json"),
        )
        .replace("/*CONFIGURATION*/", include_str!("../ui/configuration.js"))
        .replace("/*CONTROLS*/", include_str!("../ui/controls.js"))
        .replace("/*AUTOTEST*/false", if test { "true" } else { "false" });
    wry::WebViewBuilder::new()
        .with_html(html)
        .with_incognito(true)
        .with_navigation_handler(|url| url == "about:blank" || url.is_empty())
        .with_new_window_req_handler(|_, _| wry::NewWindowResponse::Deny)
        .with_ipc_handler(move |req| {
            // Only the native menu can end all environments and their holds.
            if req.body() == "quit" {
                return;
            }
            if req.body().len() <= 240
                || ((req.body().starts_with("project-dependency~")
                    || req.body().starts_with("project-shared~"))
                    && req.body().len() <= 1024)
                || (req.body().starts_with("project-")
                    && req.body().contains("unit")
                    && req.body().len() <= 2304)
                || (req.body().starts_with("project-approve~") && req.body().len() <= 4096)
                || (req.body().starts_with("project-config-preview-") && req.body().len() <= 65560)
            {
                let _ = bridge.try_send(req.body().clone());
            }
        })
        .build(window)
}

/// `show` opens the window at once, as after an update. Otherwise the window
/// waits until someone opens Cradle or switches to it.
pub fn launch(test: bool, show: bool) -> Result<()> {
    if update::misplaced() && !test {
        std::process::Command::new("/usr/bin/osascript")
            .args(["-e", r#"display dialog "Drag Cradle to your Applications folder in Finder, then open it from there. Codex and Claude need it to stay in one place.\n\nIf it is already there, macOS is running a temporary copy. Drag Cradle to the desktop and back to Applications." with title "Cradle" buttons {"OK"} default button "OK""#])
            .status()?;
        return Ok(());
    }
    let label = worktrees::development().and_then(|root| {
        Some(
            root.file_name()?
                .to_string_lossy()
                .trim_start_matches("cradle-")
                .to_owned(),
        )
    });
    let title = label
        .as_ref()
        .map_or_else(|| "Cradle".to_owned(), |name| format!("Cradle · {name}"));
    let mut events = EventLoopBuilder::<Ui>::with_user_event().build();
    // Only the primary app owns a status item, and it is in Command-Tab and the
    // Dock for as long as it runs. Linked builds stay in the background until a
    // developer explicitly uses tools/worktree show.
    #[cfg(target_os = "macos")]
    if !test {
        use tao::platform::macos::{ActivationPolicy, EventLoopExtMacOS};
        if label.is_some() {
            events.set_activation_policy(ActivationPolicy::Accessory);
        }
        events.set_activate_ignoring_other_apps(false);
    }
    let window = WindowBuilder::new()
        .with_title(title)
        .with_visible(false)
        .with_inner_size(LogicalSize::new(1060., 790.))
        .with_min_inner_size(LogicalSize::new(825., 640.))
        .build(&events)?;
    let (tx, rx) = mpsc::channel::<String>(8);
    let (menu, menu_rx) = if label.is_none() && !test {
        let (menu_tx, menu_rx) = mpsc::channel(8);
        (
            Some(menu::StatusMenu::install(events.create_proxy(), menu_tx)?),
            Some(menu_rx),
        )
    } else {
        (None, None)
    };
    // Background worktrees do not need a WebKit process.
    let mut webview = if label.is_none() || test {
        Some(make_view(&window, tx.clone(), test)?)
    } else {
        None
    };
    let proxy = events.create_proxy();
    std::thread::spawn(move || {
        let result = crate::runtime()
            .and_then(|rt| rt.block_on(controller(rx, menu_rx, proxy.clone(), test)));
        let _ = proxy.send_event(match result {
            Ok(()) => Ui::Exit,
            Err(e) => Ui::Failure(format!("{e:#}")),
        });
    });
    if test {
        menu::ui_test()?;
        let timeout = events.create_proxy();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(20));
            let _ = timeout.send_event(Ui::Failure("UI test timeout".into()));
        });
    }
    // The system draws this menu bar while a Cradle window is in front. Without
    // it, no text can be copied and Command-W does nothing.
    let bar = menu::bar(menu.is_some())?;
    if !test {
        bar.init_for_nsapp();
    }
    let mut leaving = false;
    let reopen = events.create_proxy();
    if show {
        let _ = reopen.send_event(Ui::Menu("show".into()));
    }
    events.run(move |event, app, flow| {
        *flow = ControlFlow::Wait;
        // A linked build joins Command-Tab and the Dock here, on its first show.
        let front = || {
            #[cfg(target_os = "macos")]
            {
                use tao::platform::macos::{ActivationPolicy, EventLoopWindowTargetExtMacOS};
                app.set_activation_policy_at_runtime(ActivationPolicy::Regular);
                app.show_application();
            }
            window.set_minimized(false);
            window.set_visible(true);
            window.set_focus();
        };
        match event {
            // Start as if the window had just been closed. Command-Tab then opens
            // it, which it can't do for a window that was never shown.
            #[cfg(target_os = "macos")]
            Event::NewEvents(StartCause::Init) if menu.is_some() => {
                use tao::platform::macos::EventLoopWindowTargetExtMacOS;
                app.hide_application();
                window.set_visible(true);
            }
            Event::UserEvent(Ui::Menu(action)) => match action.as_str() {
                "show" | "update" | "find" => {
                    if webview.is_none() {
                        match make_view(&window, tx.clone(), test) {
                            Ok(view) => webview = Some(view),
                            Err(e) => {
                                eprintln!("Could not open the development view: {e}");
                                return;
                            }
                        }
                    }
                    front();
                    // Refresh a stale project list without dismissing a pending
                    // approval, switching tabs or interrupting an in-flight test.
                    if let Some(view) = &webview {
                        let _ = view.evaluate_script(match action.as_str() {
                            "update" => "projectView='settings';send('project-update')",
                            "find" => "findWorktree()",
                            _ => POLL,
                        });
                    }
                }
                "quit" => {
                    if let Some(menu) = &menu {
                        menu.quitting();
                    }
                    let _ = tx.try_send("quit".to_owned());
                }
                _ => {
                    if let Some(menu) = &menu {
                        menu.request(menu::Request::Action(action));
                    }
                }
            },
            Event::UserEvent(Ui::QuitFailed(message)) => {
                front();
                if let Some(menu) = &menu {
                    menu.error(&message);
                }
                if let Some(view) = &webview {
                    let reply = json!({"kind":"project-error","error":message});
                    let _ = view.evaluate_script(&format!("window.receive({reply})"));
                }
            }
            Event::UserEvent(Ui::MenuResult(result)) => {
                if let Some(menu) = &menu {
                    menu.update(result);
                }
            }
            Event::UserEvent(Ui::Reply(value)) => {
                if let Some(view) = &webview
                    && let Err(e) = view.evaluate_script(&format!("window.receive({value})"))
                {
                    eprintln!("View error {e}");
                }
                if let Some(menu) = &menu {
                    match value["kind"].as_str() {
                        Some("projects") => menu.request(menu::Request::Dashboard(value)),
                        Some("project-error") => menu.error(
                            value["error"]
                                .as_str()
                                .unwrap_or("Show Cradle for details."),
                        ),
                        _ => (),
                    }
                }
            }
            // Opening Cradle again in Finder or Spotlight brings its window back.
            Event::Reopen { .. } => {
                let _ = reopen.send_event(Ui::Menu("show".into()));
            }
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                // Hide the app and not just its window. Command-Tab and the
                // Dock then bring the window back without another step.
                #[cfg(target_os = "macos")]
                {
                    use tao::platform::macos::EventLoopWindowTargetExtMacOS;
                    app.hide_application();
                }
                #[cfg(not(target_os = "macos"))]
                window.set_visible(false);
                let _ = tx.try_send("hide".to_owned());
            }
            Event::WindowEvent {
                event: WindowEvent::Focused(true),
                ..
            } => {
                if let Some(view) = &webview {
                    let _ = view.evaluate_script(POLL);
                }
            }
            Event::UserEvent(Ui::Failure(e)) => {
                eprintln!("{e}");
                leaving = true;
                *flow = ControlFlow::ExitWithCode(1);
            }
            Event::UserEvent(Ui::Exit) => {
                leaving = true;
                *flow = ControlFlow::Exit;
            }
            // Quit in the Dock, and logging out, end the app directly. Keep the
            // promise of Quit Cradle: no environment stays behind unseen.
            Event::LoopDestroyed if !leaving && menu.is_some() => crate::projects::quit_later(),
            _ => (),
        }
    })
}
