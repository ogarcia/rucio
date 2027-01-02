use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gloo_timers::future::sleep;
use leptos::prelude::*;
use leptos::task::spawn_local;
use rust_i18n::t;

use crate::icons::{self, Icon};
use crate::types::{
    EmuleConnectivity, EmuleStatusResponse, MetricsResponse, PeerInfo, PeersResponse,
    StatusResponse, UpdateInfo, class_badge, format_ratio, format_size, format_speed_full,
    format_uptime, reachability_hint,
};

async fn api_fetch_emule_status() -> Option<EmuleStatusResponse> {
    gloo_net::http::Request::get(&crate::api::api("/api/v1/emule/status"))
        .send()
        .await
        .ok()?
        .json::<EmuleStatusResponse>()
        .await
        .ok()
}

/// Force a release check (the About panel's manual button). The daemon applies
/// a 10-minute floor, so a quick second press returns the cached result.
async fn api_check_update() -> Option<UpdateInfo> {
    gloo_net::http::Request::post(&crate::api::api("/api/v1/update/check"))
        .send()
        .await
        .ok()?
        .json::<UpdateInfo>()
        .await
        .ok()
}

/// Close a modal / overlay / panel when the user presses Escape. Call once in the
/// component body. Each of these surfaces is mounted only while it is open (via
/// `<Show>` or an `Option::map`), so the global keydown listener is registered on
/// mount and removed on unmount — only the visible surface reacts. Modals still
/// ignore backdrop clicks; Escape and the buttons/X are the only ways to close.
pub fn close_on_escape(on_close: impl Fn() + 'static) {
    let handle = window_event_listener(leptos::ev::keydown, move |e| {
        if e.key() == "Escape" {
            on_close();
        }
    });
    on_cleanup(move || handle.remove());
}

/// (label, css class, tooltip) for the eMule connectivity badge, reusing
/// node-class styles. The tooltip explains what the value means for a newcomer.
fn emule_conn_badge(c: EmuleConnectivity) -> (String, &'static str, String) {
    match c {
        EmuleConnectivity::Open => (
            t!("overlay.emule.open").to_string(),
            "badge badge-high badge-help",
            t!("overlay.emule.conn_tip_open").to_string(),
        ),
        EmuleConnectivity::Firewalled => (
            t!("overlay.emule.firewalled").to_string(),
            "badge badge-low badge-help",
            t!("overlay.emule.conn_tip_firewalled").to_string(),
        ),
        EmuleConnectivity::Unknown => (
            t!("overlay.emule.unknown").to_string(),
            "badge badge-unknown badge-help",
            t!("overlay.emule.conn_tip_unknown").to_string(),
        ),
    }
}

/// Explanatory tooltip for the Rucio node-class badge, keyed on the raw class
/// string. Mirrors `class_badge`; split out so the shared badge helper (also
/// used in the peers list) keeps its signature.
fn class_tip(class: &str) -> String {
    match class {
        "HighId" => t!("overlay.node.class_tip_high").to_string(),
        "LowId" => t!("overlay.node.class_tip_low").to_string(),
        _ => t!("overlay.node.class_tip_unknown").to_string(),
    }
}

#[component]
pub fn NodeStatusPanel(
    status: RwSignal<Option<StatusResponse>>,
    active_panel: RwSignal<Option<super::Panel>>,
) -> impl IntoView {
    let close = move || active_panel.set(None);
    close_on_escape(close);

    // Fetch the eMule/Kad2 status once when the panel opens. Guard the signal
    // write with `alive` so a late response after the modal closes can't write
    // to a disposed scope.
    let emule: RwSignal<Option<EmuleStatusResponse>> = RwSignal::new(None);
    let alive = Arc::new(AtomicBool::new(true));
    let alive_cleanup = alive.clone();
    on_cleanup(move || alive_cleanup.store(false, Ordering::Relaxed));
    spawn_local(async move {
        if let Some(s) = api_fetch_emule_status().await
            && alive.load(Ordering::Relaxed)
        {
            emule.set(Some(s));
        }
    });

    view! {
        <div class="overlay-backdrop">
            <div class="overlay" on:click=move |e| e.stop_propagation()>
                <div class="overlay-header">
                    <span class="overlay-title">{t!("overlay.node.title")}</span>
                    <button class="overlay-close" on:click=move |_| close()>
                        <Icon paths=icons::X/>
                    </button>
                </div>
                <div class="overlay-body">
                    {move || match status.get() {
                        None => view! { <p class="loading">{t!("overlay.loading")}</p> }.into_any(),
                        Some(s) => {
                            let (label, css) = class_badge(&s.class);
                            let tip = class_tip(&s.class);
                            // Reachability detail is only useful while LowID.
                            let reach = reachability_hint(&s.class, &s.reachability);
                            let uptime = format_uptime(s.uptime_secs);
                            view! {
                                // Only label this section when the eMule section
                                // is also shown, so a single-section panel stays
                                // clean but a two-section one reads consistently.
                                {move || emule.get()
                                    .filter(|e| e.feature_enabled && e.runtime_enabled)
                                    .map(|_| view! {
                                        <p class="section-label">"Rucio / libp2p"</p>
                                    })}
                                <dl class="panel-dl">
                                    <dt>{t!("overlay.node.version")}</dt>
                                    <dd>{format!("{}{}", s.version, commit_suffix(&s.commit))}</dd>
                                    <dt>{t!("overlay.node.class")}</dt>
                                    <dd>
                                        <span
                                            class=format!("{css} badge-help")
                                            title=tip
                                        >{label}</span>
                                        {reach.map(|h| view! {
                                            <span class="muted reach-hint">{h}</span>
                                        })}
                                    </dd>
                                    <dt>{t!("overlay.node.peer_id")}</dt>
                                    <dd class="mono">{s.peer_id}</dd>
                                    <dt>{t!("overlay.node.peers")}</dt>
                                    <dd>{s.connected_peers.to_string()}</dd>
                                    <dt>{t!("overlay.node.active_downloads")}</dt>
                                    <dd>{s.active_downloads.to_string()}</dd>
                                    <dt>{t!("overlay.node.active_uploads")}</dt>
                                    <dd>{s.active_uploads.to_string()}</dd>
                                    <dt>{t!("overlay.node.uptime")}</dt>
                                    <dd>{uptime}</dd>
                                    {s.external_ip.map(|ip| view! {
                                        <dt>{t!("overlay.node.external_ip")}</dt>
                                        <dd class="mono">{ip}</dd>
                                    })}
                                </dl>
                            }.into_any()
                        }
                    }}
                    // eMule / Kad2 section — only when the subsystem is available.
                    {move || emule.get()
                        .filter(|e| e.feature_enabled && e.runtime_enabled)
                        .map(|e| {
                            let (clabel, ccss, ctip) = emule_conn_badge(e.connectivity);
                            view! {
                                <p class="section-label">"eMule / Kad2"</p>
                                <dl class="panel-dl">
                                    <dt>{t!("overlay.emule.connectivity")}</dt>
                                    <dd><span class=ccss title=ctip>{clabel}</span></dd>
                                    <dt>{t!("overlay.emule.kad_contacts")}</dt>
                                    <dd>{e.connected_peers.to_string()}</dd>
                                    <dt>"nodes.dat"</dt>
                                    <dd>{
                                        if e.nodes_dat_present {
                                            t!("overlay.emule.contacts", n = e.contacts).to_string()
                                        } else {
                                            t!("overlay.emule.missing").to_string()
                                        }
                                    }</dd>
                                    {e.tcp_port.map(|p| view! {
                                        <dt>{t!("overlay.emule.tcp_port")}</dt>
                                        <dd>{p.to_string()}</dd>
                                    })}
                                    {e.udp_port.map(|p| view! {
                                        <dt>{t!("overlay.emule.udp_port")}</dt>
                                        <dd>{p.to_string()}</dd>
                                    })}
                                    <dt>{t!("overlay.emule.active_downloads")}</dt>
                                    <dd>{e.active_downloads.to_string()}</dd>
                                    <dt>{t!("overlay.emule.upload_slots")}</dt>
                                    <dd>{format!("{} / {}", e.upload_slots_in_use, e.upload_slots_total)}</dd>
                                    <dt>{t!("overlay.emule.inbound_conns")}</dt>
                                    <dd>{e.inbound_connections.to_string()}</dd>
                                    {e.external_ip.map(|ip| view! {
                                        <dt>{t!("overlay.emule.external_ip")}</dt>
                                        <dd class="mono">{ip}</dd>
                                    })}
                                </dl>
                            }
                        })}
                </div>
            </div>
        </div>
    }
}

#[component]
pub fn StatsPanel(active_panel: RwSignal<Option<super::Panel>>) -> impl IntoView {
    let close = move || active_panel.set(None);
    close_on_escape(close);
    let metrics: RwSignal<Option<MetricsResponse>> = RwSignal::new(None);

    let alive = Arc::new(AtomicBool::new(true));
    let alive_cleanup = alive.clone();
    on_cleanup(move || alive_cleanup.store(false, Ordering::Relaxed));

    spawn_local(async move {
        loop {
            if !alive.load(Ordering::Relaxed) {
                break;
            }
            if let Ok(resp) = gloo_net::http::Request::get(&crate::api::api("/api/v1/metrics"))
                .send()
                .await
                && let Ok(m) = resp.json::<MetricsResponse>().await
                && alive.load(Ordering::Relaxed)
            {
                metrics.set(Some(m));
            }
            if !alive.load(Ordering::Relaxed) {
                break;
            }
            sleep(Duration::from_secs(2)).await;
        }
    });

    view! {
        <div class="overlay-backdrop">
            <div class="overlay" on:click=move |e| e.stop_propagation()>
                <div class="overlay-header">
                    <span class="overlay-title">{t!("overlay.stats.title")}</span>
                    <button class="overlay-close" on:click=move |_| close()>
                        <Icon paths=icons::X/>
                    </button>
                </div>
                <div class="overlay-body">
                    {move || match metrics.get() {
                        None => view! { <p class="loading">{t!("overlay.loading")}</p> }.into_any(),
                        Some(m) => {
                            let s = &m.session;
                            let t = &m.total;
                            view! {
                                <p class="section-label">{t!("overlay.stats.session")}</p>
                                // Uptime is session-wide (not per network) — shown once.
                                <dl class="panel-dl">
                                    <dt>{t!("overlay.stats.uptime")}</dt>
                                    <dd>{format_uptime(s.uptime_secs())}</dd>
                                </dl>
                                {match m.session_emule.clone() {
                                    // eMule active → split the live session by network.
                                    Some(e) => session_split(
                                        s.clone(),
                                        e,
                                        m.download_conns,
                                        m.download_conns_emule.unwrap_or(0),
                                        m.upload_conns,
                                        m.upload_conns_emule.unwrap_or(0),
                                    )
                                    .into_any(),
                                    // No eMule → a single combined column, as before.
                                    None => {
                                        session_single(s.clone(), m.download_conns, m.upload_conns)
                                            .into_any()
                                    }
                                }}

                                <p class="section-label">{t!("overlay.stats.total")}</p>
                                <dl class="panel-dl">
                                    <dt>{t!("overlay.stats.uptime")}</dt>
                                    <dd>{format_uptime(t.uptime_seconds)}</dd>
                                    <dt>{t!("overlay.stats.downloaded")}</dt>
                                    <dd>{format_size(t.downloaded_bytes)}</dd>
                                    <dt>{t!("overlay.stats.uploaded")}</dt>
                                    <dd>{format_size(t.uploaded_bytes)}</dd>
                                    <dt>{t!("overlay.stats.ratio")}</dt>
                                    <dd>{format_ratio(t.ratio, t.uploaded_bytes)}</dd>
                                    <dt>{t!("overlay.stats.chunks_received")}</dt>
                                    <dd>{t.chunks_received.to_string()}</dd>
                                    <dt>{t!("overlay.stats.chunks_served")}</dt>
                                    <dd>{t.chunks_served.to_string()}</dd>
                                    {(t.chunks_rejected > 0).then(|| view! {
                                        <dt>{t!("overlay.stats.chunks_rejected")}</dt>
                                        <dd class="dl-error">{t.chunks_rejected.to_string()}</dd>
                                    })}
                                </dl>
                            }.into_any()
                        }
                    }}
                </div>
            </div>
        </div>
    }
}

#[component]
pub fn AddressesPanel(
    status: RwSignal<Option<StatusResponse>>,
    active_panel: RwSignal<Option<super::Panel>>,
) -> impl IntoView {
    let close = move || active_panel.set(None);
    close_on_escape(close);
    view! {
        <div class="overlay-backdrop">
            <div class="overlay" on:click=move |e| e.stop_propagation()>
                <div class="overlay-header">
                    <span class="overlay-title">{t!("overlay.addr.title")}</span>
                    <button class="overlay-close" on:click=move |_| close()>
                        <Icon paths=icons::X/>
                    </button>
                </div>
                <div class="overlay-body">
                    {move || match status.get() {
                        None => view! { <p class="loading">{t!("overlay.loading")}</p> }.into_any(),
                        Some(s) => view! {
                            <p class="section-label">{t!("overlay.addr.listen")}</p>
                            <ul class="addr-list">
                                {s.listen_addrs.into_iter()
                                    .map(|a| view! { <li>{a}</li> })
                                    .collect_view()}
                            </ul>
                            <p class="section-label">{t!("overlay.addr.observed")}</p>
                            <ul class="addr-list">
                                {if s.observed_addrs.is_empty() {
                                    view! { <li class="muted">{t!("overlay.addr.none_yet")}</li> }.into_any()
                                } else {
                                    s.observed_addrs.into_iter()
                                        .map(|a| view! { <li>{a}</li> })
                                        .collect_view()
                                        .into_any()
                                }}
                            </ul>
                        }.into_any()
                    }}
                </div>
            </div>
        </div>
    }
}

/// Recently-seen peers (GET /api/v1/peers): a directory of known peers with
/// their connectivity class and addresses. Polled every few seconds while open.
#[component]
pub fn PeersPanel(active_panel: RwSignal<Option<super::Panel>>) -> impl IntoView {
    let close = move || active_panel.set(None);
    close_on_escape(close);
    let peers: RwSignal<Option<Vec<PeerInfo>>> = RwSignal::new(None);

    let alive = Arc::new(AtomicBool::new(true));
    let alive_cleanup = alive.clone();
    on_cleanup(move || alive_cleanup.store(false, Ordering::Relaxed));

    spawn_local(async move {
        loop {
            if !alive.load(Ordering::Relaxed) {
                break;
            }
            if let Ok(resp) = gloo_net::http::Request::get(&crate::api::api("/api/v1/peers"))
                .send()
                .await
                && let Ok(p) = resp.json::<PeersResponse>().await
                && alive.load(Ordering::Relaxed)
            {
                peers.set(Some(p.peers));
            }
            if !alive.load(Ordering::Relaxed) {
                break;
            }
            sleep(Duration::from_secs(5)).await;
        }
    });

    view! {
        <div class="overlay-backdrop">
            <div class="overlay" on:click=move |e| e.stop_propagation()>
                <div class="overlay-header">
                    <span class="overlay-title">{t!("overlay.peers.title")}</span>
                    <button class="overlay-close" on:click=move |_| close()>
                        <Icon paths=icons::X/>
                    </button>
                </div>
                <div class="overlay-body">
                    <p class="panel-note">
                        {t!("overlay.peers.note")}
                    </p>
                    {move || match peers.get() {
                        None => view! { <p class="loading">{t!("overlay.loading")}</p> }.into_any(),
                        Some(list) if list.is_empty() => {
                            view! { <p class="muted">{t!("overlay.peers.none")}</p> }.into_any()
                        }
                        Some(list) => {
                            let count = list.len();
                            view! {
                                <ul class="peer-list">
                                    {list.into_iter().map(|p| {
                                        let (label, css) = class_badge(&p.class);
                                        let peer_id_title = p.peer_id.clone();
                                        let addr = if p.addresses.is_empty() {
                                            "—".to_string()
                                        } else if p.addresses.len() == 1 {
                                            p.addresses[0].clone()
                                        } else {
                                            t!("overlay.peers.addresses", n = p.addresses.len()).to_string()
                                        };
                                        let agent = p.agent_version.map(|a| view! {
                                            <span class="peer-agent">{a}</span>
                                        });
                                        view! {
                                            <li class="peer-item">
                                                <div class="peer-head">
                                                    <span class=css>{label}</span>
                                                    <span class="mono peer-id" title=peer_id_title>
                                                        {p.peer_id}
                                                    </span>
                                                </div>
                                                {agent}
                                                <span class="peer-addr">{addr}</span>
                                            </li>
                                        }
                                    }).collect_view()}
                                </ul>
                                <p class="section-label">
                                    {t!("overlay.peers.known", n = count)}
                                </p>
                            }.into_any()
                        }
                    }}
                </div>
            </div>
        </div>
    }
}

/// ` (49e59a1)` when the daemon reported a git commit hash, else empty.
/// Appended after the version in both the About panel and the node-status
/// modal. `commit` is empty when git wasn't available at the daemon's build
/// time (the daemon is the single source of truth — see `/api/v1/status`).
fn commit_suffix(commit: &str) -> String {
    if commit.is_empty() {
        String::new()
    } else {
        format!(" ({commit})")
    }
}

/// About-panel version line: `v0.36.0-dev` or `v0.36.0-dev (49e59a1)`.
fn version_string(status: &StatusResponse) -> String {
    format!("v{}{}", status.version, commit_suffix(&status.commit))
}

/// Quick reference: version, repository and where to report issues. The release
/// update check runs inline below the version: a button that, once pressed,
/// is replaced in place by the result (Firefox/Chrome show the result directly,
/// but we must not check on open — contacting GitHub is the user's choice).
#[component]
pub fn AboutPanel(
    status: RwSignal<Option<StatusResponse>>,
    active_panel: RwSignal<Option<super::Panel>>,
) -> impl IntoView {
    let close = move || active_panel.set(None);
    close_on_escape(close);
    const REPO: &str = "https://github.com/ogarcia/rucio";

    let info: RwSignal<Option<UpdateInfo>> = RwSignal::new(None);
    let checking = RwSignal::new(false);
    let failed = RwSignal::new(false);
    // Flipped on unmount so a late response can't write to a disposed scope.
    let alive = Arc::new(AtomicBool::new(true));
    {
        let alive = alive.clone();
        on_cleanup(move || alive.store(false, Ordering::Relaxed));
    }
    // The manual check: force a fresh look (the daemon floor-limits to one real
    // GitHub hit per 10 minutes). A `Callback` so it stays Copy for reuse in
    // the reactive view below.
    let check = Callback::new(move |()| {
        if checking.get_untracked() {
            return;
        }
        checking.set(true);
        failed.set(false);
        let alive = alive.clone();
        spawn_local(async move {
            let res = api_check_update().await;
            if !alive.load(Ordering::Relaxed) {
                return;
            }
            match res {
                Some(i) => info.set(Some(i)),
                None => failed.set(true),
            }
            checking.set(false);
        });
    });

    view! {
        <div class="overlay-backdrop">
            <div class="overlay" on:click=move |e| e.stop_propagation()>
                <div class="overlay-header">
                    <span class="overlay-title">{t!("overlay.about.title")}</span>
                    <button class="overlay-close" on:click=move |_| close()>
                        <Icon paths=icons::X/>
                    </button>
                </div>
                <div class="overlay-body" style="text-align: center;">
                    <svg
                        viewBox="0 0 24 24" width="72" height="72"
                        fill="none" stroke="currentColor" stroke-width="2"
                        stroke-linecap="round" stroke-linejoin="round"
                        style="color: var(--accent); margin: 0.25rem auto 0.75rem; display: block;"
                        aria-hidden="true"
                        inner_html=icons::LOGO
                    ></svg>
                    <div style="font-size: 1.3rem; font-weight: 600;">"Rucio"</div>
                    <div style="color: var(--text-3); margin-top: 0.15rem;">
                        {move || status.get().map(|s| version_string(&s)).unwrap_or_default()}
                    </div>

                    // The update line: the button, replaced in place by
                    // "checking…" and then the result once pressed.
                    <div class="about-update-line">
                        {move || {
                            if checking.get() {
                                return view! {
                                    <span class="update-checking">{t!("overlay.update.checking")}</span>
                                }.into_any();
                            }
                            if let Some(i) = info.get() {
                                return if i.newer {
                                    let url = i.release_url.clone();
                                    let latest = i.latest.clone().unwrap_or_default();
                                    view! {
                                        <p class="update-available">
                                            {t!("overlay.update.available_v", v = latest)}
                                        </p>
                                        // The notes live on GitHub; link out rather
                                        // than re-render markdown here.
                                        {url.map(|u| view! {
                                            <a
                                                class="btn-sm btn-primary update-release-link"
                                                href=u target="_blank" rel="noopener noreferrer"
                                            >{t!("overlay.update.view_release")}</a>
                                        })}
                                    }.into_any()
                                } else {
                                    view! {
                                        <p class="update-uptodate">{t!("overlay.update.up_to_date")}</p>
                                    }.into_any()
                                };
                            }
                            // Not yet checked: show the button (and a retry-able
                            // error line if the last attempt failed).
                            view! {
                                {failed.get().then(|| view! {
                                    <p class="update-failed">{t!("overlay.update.failed")}</p>
                                })}
                                <button
                                    class="btn-sm"
                                    on:click=move |_| check.run(())
                                >{t!("overlay.update.check")}</button>
                            }.into_any()
                        }}
                    </div>

                    <p style="color: var(--text-2); margin: 0.9rem 0 1.1rem;">
                        {t!("overlay.about.tagline")}
                    </p>
                    <div style="display: flex; flex-direction: column; gap: 0.6rem;">
                        <a
                            href=REPO target="_blank" rel="noopener noreferrer"
                            style="color: var(--accent);"
                        >{t!("overlay.about.source")}</a>
                        <a
                            href=format!("{REPO}/issues/new")
                            target="_blank" rel="noopener noreferrer"
                            style="color: var(--accent);"
                        >{t!("overlay.about.report")}</a>
                    </div>
                </div>
            </div>
        </div>
    }
}

/// The live session stats as a single combined column (no eMule split): the
/// view shown when the daemon reports no per-network breakdown.
fn session_single(
    s: crate::types::SessionMetrics,
    download_conns: usize,
    upload_conns: usize,
) -> impl IntoView {
    view! {
        <dl class="panel-dl">
            <dt>{t!("overlay.stats.speed_down")}</dt>
            <dd>{format_speed_full(s.download_speed)}</dd>
            <dt>{t!("overlay.stats.speed_up")}</dt>
            <dd>{format_speed_full(s.upload_speed)}</dd>
            <dt>{t!("overlay.stats.conns_down")}</dt>
            <dd>{download_conns.to_string()}</dd>
            <dt>{t!("overlay.stats.conns_up")}</dt>
            <dd>{upload_conns.to_string()}</dd>
            <dt>{t!("overlay.stats.downloaded")}</dt>
            <dd>{format_size(s.downloaded_bytes)}</dd>
            <dt>{t!("overlay.stats.uploaded")}</dt>
            <dd>{format_size(s.uploaded_bytes)}</dd>
            <dt>{t!("overlay.stats.ratio")}</dt>
            <dd>{format_ratio(s.ratio, s.uploaded_bytes)}</dd>
            <dt>{t!("overlay.stats.chunks_received")}</dt>
            <dd>{s.chunks_received.to_string()}</dd>
            <dt>{t!("overlay.stats.chunks_served")}</dt>
            <dd>{s.chunks_served.to_string()}</dd>
            {(s.chunks_rejected > 0).then(|| view! {
                <dt>{t!("overlay.stats.chunks_rejected")}</dt>
                <dd class="dl-error">{s.chunks_rejected.to_string()}</dd>
            })}
        </dl>
    }
}

/// The live session stats split into rucio · eMule · Total columns. `s` is the
/// combined total (what the daemon already reports), `e` the eMule-only slice;
/// the rucio column is derived as `s − e` per field so the three always add up.
#[allow(clippy::too_many_arguments)]
fn session_split(
    s: crate::types::SessionMetrics,
    e: crate::types::SessionMetrics,
    download_conns: usize,
    download_conns_emule: usize,
    upload_conns: usize,
    upload_conns_emule: usize,
) -> impl IntoView {
    // rucio = total − eMule, per field (saturating: display-only, never negative).
    let r_dl_spd = s.download_speed.saturating_sub(e.download_speed);
    let r_ul_spd = s.upload_speed.saturating_sub(e.upload_speed);
    let r_dl = s.downloaded_bytes.saturating_sub(e.downloaded_bytes);
    let r_ul = s.uploaded_bytes.saturating_sub(e.uploaded_bytes);
    let r_cr = s.chunks_received.saturating_sub(e.chunks_received);
    let r_cs = s.chunks_served.saturating_sub(e.chunks_served);
    let r_crej = s.chunks_rejected.saturating_sub(e.chunks_rejected);
    let r_dc = download_conns.saturating_sub(download_conns_emule);
    let r_uc = upload_conns.saturating_sub(upload_conns_emule);
    // A per-column ratio from that column's own up/down bytes.
    let ratio =
        |up: u64, down: u64| -> Option<f64> { (down > 0).then_some(up as f64 / down as f64) };
    let show_rej = s.chunks_rejected > 0;

    view! {
        <div class="stats-split">
            <span></span>
            <span class="stats-col-h">"rucio"</span>
            <span class="stats-col-h">"eMule"</span>
            <span class="stats-col-h">{t!("overlay.stats.col_total")}</span>

            <span class="stats-row-l">{t!("overlay.stats.speed_down")}</span>
            <span>{format_speed_full(r_dl_spd)}</span>
            <span>{format_speed_full(e.download_speed)}</span>
            <span>{format_speed_full(s.download_speed)}</span>

            <span class="stats-row-l">{t!("overlay.stats.speed_up")}</span>
            <span>{format_speed_full(r_ul_spd)}</span>
            <span>{format_speed_full(e.upload_speed)}</span>
            <span>{format_speed_full(s.upload_speed)}</span>

            <span class="stats-row-l">{t!("overlay.stats.conns_down")}</span>
            <span>{r_dc.to_string()}</span>
            <span>{download_conns_emule.to_string()}</span>
            <span>{download_conns.to_string()}</span>

            <span class="stats-row-l">{t!("overlay.stats.conns_up")}</span>
            <span>{r_uc.to_string()}</span>
            <span>{upload_conns_emule.to_string()}</span>
            <span>{upload_conns.to_string()}</span>

            <span class="stats-row-l">{t!("overlay.stats.downloaded")}</span>
            <span>{format_size(r_dl)}</span>
            <span>{format_size(e.downloaded_bytes)}</span>
            <span>{format_size(s.downloaded_bytes)}</span>

            <span class="stats-row-l">{t!("overlay.stats.uploaded")}</span>
            <span>{format_size(r_ul)}</span>
            <span>{format_size(e.uploaded_bytes)}</span>
            <span>{format_size(s.uploaded_bytes)}</span>

            <span class="stats-row-l">{t!("overlay.stats.ratio")}</span>
            <span>{format_ratio(ratio(r_ul, r_dl), r_ul)}</span>
            <span>{format_ratio(ratio(e.uploaded_bytes, e.downloaded_bytes), e.uploaded_bytes)}</span>
            <span>{format_ratio(s.ratio, s.uploaded_bytes)}</span>

            <span class="stats-row-l">{t!("overlay.stats.chunks_received")}</span>
            <span>{r_cr.to_string()}</span>
            <span>{e.chunks_received.to_string()}</span>
            <span>{s.chunks_received.to_string()}</span>

            <span class="stats-row-l">{t!("overlay.stats.chunks_served")}</span>
            <span>{r_cs.to_string()}</span>
            <span>{e.chunks_served.to_string()}</span>
            <span>{s.chunks_served.to_string()}</span>

            {show_rej.then(|| view! {
                <span class="stats-row-l">{t!("overlay.stats.chunks_rejected")}</span>
                <span class="dl-error">{r_crej.to_string()}</span>
                <span class="dl-error">{e.chunks_rejected.to_string()}</span>
                <span class="dl-error">{s.chunks_rejected.to_string()}</span>
            })}
        </div>
    }
}
