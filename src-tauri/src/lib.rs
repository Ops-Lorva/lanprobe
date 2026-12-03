mod updater;

use updater::UpdateInfo;
use lanprobe_core::interfaces::{get_interface_details, list_interfaces_up, InterfaceDetails};
use lanprobe_core::configure::{apply_dhcp, apply_static, NetworkConfig};
use lanprobe_core::permissions::{has_permissions, install_permissions};

use lanprobe_core::discovery::{parse_cidr, get_hostname, read_arp_table, scan_interface, get_local_network_cidr, DiscoveredHost};
use lanprobe_core::ping::ping_once_fast_retry;
use lanprobe_core::ports::{scan_ports, scan_udp_ports, PortResult};
use lanprobe_core::sla::{compute_sla, PingSample, SlaStats};
use lanprobe_core::speedtest::{run_speedtest, SpeedResult};
use lanprobe_core::iperf::run_iperf3;
use lanprobe_core::internet::{run_internet_monitor, InternetTick};
use lanprobe_core::public_ip::{get_public_ip, PublicIpInfo};
use lanprobe_server::state::{AppState, BroadcastEvent};
use tauri::Emitter;
use serde::Deserialize;
use std::net::Ipv4Addr;
use std::time::Duration;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tauri::AppHandle;

/// Handle du serveur HTTPS embarqué, quand le toggle "Mode serveur" est ON.
/// `None` = serveur arrêté. Stocké dans un `AsyncMutex` parce que
/// `shutdown()` est async.

#[tauri::command]
async fn cmd_check_update() -> Result<UpdateInfo, String> {
    updater::check_update_impl().await
}

#[tauri::command]
async fn cmd_apply_update(url: String, asset_name: String) -> Result<String, String> {
    updater::apply_update_impl(url, asset_name).await
}

/// `AppState` partagé entre les commandes Tauri et le serveur HTTP
/// embarqué quand il tourne. Toutes les opérations réseau (ping, scan,
/// discovery, monitoring, internet) lisent et écrivent les mêmes
/// handles, ce qui permet à un client web connecté de voir l'état
/// courant du desktop et de recevoir les events en live.
type SharedState = Arc<AppState>;

/// Résout l'IPv4 source à utiliser pour toutes les opérations réseau,
/// en lisant l'interface désignée par l'utilisateur. Strict : si
/// l'interface est sélectionnée mais sans IPv4, on refuse au lieu de
/// retomber sur la route par défaut.
fn resolve_src_strict(state: &SharedState) -> Result<Option<Ipv4Addr>, String> {
    let name_opt = state.selected_interface.lock().unwrap_or_else(|p| p.into_inner()).clone();
    let Some(name) = name_opt else { return Ok(None); };
    let details = get_interface_details(&name);
    let ip_str = details.ip.ok_or_else(|| format!("L'interface « {} » n'a pas d'adresse IPv4 — choisissez-en une autre.", name))?;
    let ip: Ipv4Addr = ip_str.parse().map_err(|_| format!("Adresse IPv4 invalide sur « {}» : {}", name, ip_str))?;
    Ok(Some(ip))
}

#[derive(Deserialize, Default)]
struct ApplyStaticArgs {
    interface: String,
    ip: String,
    subnet: String,
    gateway: String,
    dns_primary: String,
    dns_secondary: Option<String>,
}

// Marqueur ASCII embarqué dans la section .rodata : permet au job CI de
// grep la version attendue via `strings` sans dépendre de l'encodage UTF-16
// de la ressource PE VS_VERSION_INFO. #[used] + #[no_mangle] empêchent le
// linker d'optimiser la constante sous prétexte qu'elle semble inutilisée.
#[used]
#[unsafe(no_mangle)]
static LANPROBE_BUILD_VERSION: &[u8] = concat!("LANPROBE_BUILD_VERSION=", env!("CARGO_PKG_VERSION"), "\0").as_bytes();

#[tauri::command]
fn cmd_app_version(app: AppHandle) -> String {
    // On prend la version depuis le package_info Tauri (issu de tauri.conf.json
    // via tauri-build) plutôt que env!("CARGO_PKG_VERSION") directement : en CI
    // Windows, Cargo n'invalidait pas toujours lib.rs lors d'un bump de version,
    // et le binaire embarquait une version périmée côté Settings.
    let _ = LANPROBE_BUILD_VERSION; // force-référence pour que le linker garde le marqueur
    app.package_info().version.to_string()
}

/// Retourne "pkg", "dmg", ou "unknown" selon le mode d'installation macOS.
/// Sur les autres plateformes retourne toujours "unknown".
#[tauri::command]
fn cmd_install_type() -> String {
    #[cfg(target_os = "macos")]
    {
        // Le PKG inscrit un receipt lisible par pkgutil. On cherche sur tous
        // les packages enregistrés pour éviter les variations d'identifiant
        // (Tauri peut enregistrer io.lanprobe.app, io.lanprobe.app.pkg, etc.)
        let ok = std::process::Command::new("sh")
            .args(["-c", "pkgutil --pkgs 2>/dev/null | grep -qi lanprobe"])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if ok { "pkg".to_string() } else { "dmg".to_string() }
    }
    #[cfg(not(target_os = "macos"))]
    {
        "unknown".to_string()
    }
}

#[tauri::command]
fn cmd_check_permissions() -> bool { has_permissions() }

#[tauri::command]
fn cmd_install_permissions() -> Result<(), String> { install_permissions() }

/// Durée de vie du cache de la liste d'interfaces.
///
/// Le Dashboard la redemande à plusieurs endroits (montage, changement
/// d'interface, rafraîchissement) et chaque appel relançait un processus.
/// Quelques secondes suffisent : une interface qu'on branche ou qu'on
/// débranche n'échappe pas longtemps à la liste.
const INTERFACES_CACHE: std::time::Duration = std::time::Duration::from_secs(5);

static INTERFACES: std::sync::OnceLock<
    std::sync::Mutex<Option<(std::time::Instant, Vec<String>)>>,
> = std::sync::OnceLock::new();

/// Liste des interfaces, avec un cache court. **Bloquant** : à n'appeler que
/// depuis un fil de travail.
fn list_interfaces_cached() -> Vec<String> {
    let cell = INTERFACES.get_or_init(|| std::sync::Mutex::new(None));
    if let Ok(guard) = cell.lock() {
        if let Some((at, list)) = guard.as_ref() {
            if at.elapsed() < INTERFACES_CACHE {
                return list.clone();
            }
        }
    }
    // Seulement les liens actifs (niveau 2) : voir `list_interfaces_up`.
    let list = list_interfaces_up();
    if let Ok(mut guard) = cell.lock() {
        *guard = Some((std::time::Instant::now(), list.clone()));
    }
    list
}

// ⚠️ Ces deux commandes sont `async` et passent par `spawn_blocking`, et ce
// n'est pas cosmétique : Tauri exécute une commande SYNCHRONE sur le fil de
// l'interface. Or elles lancent des processus — `powershell Get-NetAdapter`
// sous Windows, `networksetup` sous macOS — qui coûtent plusieurs secondes
// chacun. Le Dashboard en enchaînait trois ou quatre à l'ouverture : la
// fenêtre restait figée 10 à 15 s, et Windows affichait le curseur d'attente
// parce que l'application ne répondait effectivement plus.
//
// Le relevé reste aussi lent ; ce qui change, c'est qu'il ne gèle plus rien.

#[tauri::command]
async fn cmd_list_interfaces() -> Vec<String> {
    tauri::async_runtime::spawn_blocking(list_interfaces_cached)
        .await
        .unwrap_or_default()
}

#[tauri::command]
async fn cmd_get_interface_details(name: String) -> InterfaceDetails {
    tauri::async_runtime::spawn_blocking(move || get_interface_details(&name))
        .await
        .unwrap_or_default()
}

#[tauri::command]
fn cmd_set_selected_interface(name: Option<String>, state: tauri::State<'_, SharedState>) -> Result<(), String> {
    *state.selected_interface.lock().unwrap_or_else(|p| p.into_inner()) = name.clone();
    // ⚠️ Persisté côté BACKEND, et pas seulement dans le navigateur.
    //
    // Le choix d'interface n'était restauré que par la webview, au montage du
    // Dashboard. Or le battement de cœur démarre AVANT que la webview soit
    // prête : pendant cette fenêtre, `selected_interface` valait `None` et le
    // battement sortait par la route par défaut — c'est-à-dire par un lien que
    // l'utilisateur n'a pas choisi. Le hub enregistrait alors « sonde vue à
    // l'instant » sur la foi d'un battement venu du mauvais réseau, puis plus
    // rien. Techniquement vrai, et trompeur.
    let mut data = state.config.get();
    if let Some(obj) = data.as_object_mut() {
        obj.insert(
            "selected_interface".into(),
            match &name {
                Some(n) => serde_json::Value::String(n.clone()),
                None => serde_json::Value::Null,
            },
        );
        let _ = state.config.put(data);
    }
    // Diffuse aux clients (web + desktop) pour que leur Dashboard
    // reflète le changement en live — sinon le dropdown côté web reste
    // sur l'ancienne valeur jusqu'à rechargement.
    state.emit(
        "interface:selected",
        serde_json::json!({ "name": name }),
    );
    Ok(())
}

#[tauri::command]
fn cmd_get_selected_interface(state: tauri::State<'_, SharedState>) -> Option<String> {
    state.selected_interface.lock().unwrap_or_else(|p| p.into_inner()).clone()
}

#[tauri::command]
fn cmd_get_discovery_snapshot(state: tauri::State<'_, SharedState>) -> Vec<DiscoveredHost> {
    state.discovery.snapshot()
}

#[tauri::command]
fn cmd_clear_discovery(state: tauri::State<'_, SharedState>) {
    state.discovery.clear();
}

#[tauri::command]
fn cmd_get_monitoring_snapshot(
    state: tauri::State<'_, SharedState>,
) -> std::collections::HashMap<String, Vec<lanprobe_core::ping::PingResult>> {
    state.monitoring.snapshot()
}

/// Renvoie le snapshot complet de la config frontend (settings, profils
/// réseau, profils portscan). C'est ce que tous les clients — desktop ou
/// web — utilisent pour s'hydrater au démarrage.
#[tauri::command]
fn cmd_config_get(state: tauri::State<'_, SharedState>) -> serde_json::Value {
    state.config.get()
}

/// Écrase le snapshot complet de la config frontend et diffuse un
/// event `config:update` sur le bus partagé pour que les autres clients
/// (WS + Tauri webview) se resynchronisent en temps réel.
#[tauri::command]
fn cmd_config_set(
    value: serde_json::Value,
    state: tauri::State<'_, SharedState>,
) -> Result<(), String> {
    let written = state.put_client_config(value)?;
    state.emit("config:update", written);
    Ok(())
}

/// Attend que l'interface `iface` ait une IP assignée (poll 500 ms,
/// timeout configurable). Lève le blackout dès que l'IP est disponible
/// pour ne pas allonger inutilement la fenêtre silencieuse.
async fn wait_interface_up(shared: &AppState, iface: &str, timeout: Duration) {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        let details = get_interface_details(iface);
        if details.ip.is_some() {
            shared.clear_monitoring_blackout();
            return;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    // Timeout atteint — on lève quand même le blackout pour ne pas
    // laisser le monitoring muet indéfiniment.
    shared.clear_monitoring_blackout();
}

#[tauri::command]
async fn cmd_apply_static(
    args: ApplyStaticArgs,
    state: tauri::State<'_, SharedState>,
) -> Result<(), String> {
    // Blackout généreux : couvre la transition réseau + éventuel délai DHCP/ARP.
    state.set_monitoring_blackout(Duration::from_secs(25));
    let iface = args.interface.clone();
    let result = apply_static(&NetworkConfig {
        interface: args.interface, ip: args.ip, subnet: args.subnet,
        gateway: args.gateway, dns_primary: args.dns_primary, dns_secondary: args.dns_secondary,
    });
    if result.is_err() {
        state.clear_monitoring_blackout();
        return result;
    }
    wait_interface_up(&state, &iface, Duration::from_secs(15)).await;
    Ok(())
}

#[tauri::command]
async fn cmd_apply_dhcp(
    interface: String,
    state: tauri::State<'_, SharedState>,
) -> Result<(), String> {
    // DHCP peut prendre plus longtemps (échange DORA) → blackout plus large.
    state.set_monitoring_blackout(Duration::from_secs(35));
    let result = apply_dhcp(&interface);
    if result.is_err() {
        state.clear_monitoring_blackout();
        return result;
    }
    wait_interface_up(&state, &interface, Duration::from_secs(20)).await;
    Ok(())
}

#[tauri::command]
async fn cmd_start_ping(
    ip: String,
    state: tauri::State<'_, SharedState>,
) -> Result<(), String> {
    // La boucle vit dans `lanprobe-server` : la fenêtre et une commande venue
    // du hub doivent démarrer exactement la même surveillance, avec la même
    // contrainte d'interface.
    lanprobe_server::monitor::start(state.inner(), &ip);
    Ok(())
}

#[tauri::command]
async fn cmd_stop_ping(ip: String, state: tauri::State<'_, SharedState>) -> Result<(), String> {
    lanprobe_server::monitor::stop(state.inner(), &ip);
    Ok(())
}

#[tauri::command]
fn cmd_get_local_network_cidr(
    iface_name: Option<String>,
    state: tauri::State<'_, SharedState>,
) -> Option<String> {
    let iface = &state.selected_interface;
    // On dérive le CIDR de l'interface choisie par l'utilisateur, pas de la
    // route par défaut du système : sur Windows, `ipconfig` renvoie souvent
    // l'adresse du vEthernet WSL en premier, ce qui faisait scanner le
    // mauvais réseau. Le frontend peut passer `iface_name` explicitement
    // pour éviter la race avec la persistance du state backend (Discovery
    // peut monter avant que Dashboard n'ait set l'interface côté Rust).
    let name = iface_name.or_else(|| iface.lock().unwrap_or_else(|p| p.into_inner()).clone());
    if let Some(name) = name {
        let d = get_interface_details(&name);
        if let (Some(ip), Some(mask)) = (d.ip, d.subnet) {
            let ip_parts: Vec<u8> = ip.split('.').filter_map(|p| p.parse().ok()).collect();
            let mask_parts: Vec<u8> = mask.split('.').filter_map(|p| p.parse().ok()).collect();
            if ip_parts.len() == 4 && mask_parts.len() == 4 {
                let ip_int = u32::from_be_bytes([ip_parts[0], ip_parts[1], ip_parts[2], ip_parts[3]]);
                let mask_int = u32::from_be_bytes([mask_parts[0], mask_parts[1], mask_parts[2], mask_parts[3]]);
                let prefix = mask_int.count_ones();
                let net = Ipv4Addr::from(ip_int & mask_int);
                return Some(format!("{}/{}", net, prefix));
            }
        }
    }
    get_local_network_cidr()
}

/// Lance un scan réseau en arrière-plan et émet des events :
/// - "discovery:host"  { ip, hostname, mac, latency_ms }  pour chaque hôte trouvé
/// - "discovery:done"  {}  à la fin du scan
/// Retourne immédiatement pour ne pas bloquer la navigation.
#[tauri::command]
async fn cmd_scan_network(
    cidr: String,
    state: tauri::State<'_, SharedState>,
) -> Result<(), String> {
    let (first, last) = parse_cidr(&cidr)?;
    let src = resolve_src_strict(state.inner())?;
    if state
        .scan_cancel
        .compare_exchange(true, false, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return Err("A network scan is already in progress".to_string());
    }
    state.discovery.clear();
    let shared = state.inner().clone();
    // Table ARP lue à travers l'interface choisie : deux réseaux dans le même
    // plan d'adressage, et sans filtre les voisins de l'autre lien
    // apparaissent comme des hôtes découverts.
    let scan_iface = scan_interface(
        state
            .selected_interface
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_deref(),
    );

    tokio::spawn(async move {
        let cancel = &shared.scan_cancel;
        let arp_initial = read_arp_table(scan_iface.as_ref()).await;
        if cancel.load(Ordering::SeqCst) {
            shared.emit("discovery:done", serde_json::Value::Null);
            return;
        }
        for (ip, mac) in &arp_initial {
            let ip_parsed: Option<u32> = ip.split('.').fold(Some(0u32), |acc, p| {
                acc.and_then(|a| p.parse::<u8>().ok().map(|b| (a << 8) | b as u32))
            });
            if let Some(ip_int) = ip_parsed {
                if ip_int >= first && ip_int <= last {
                    let host = DiscoveredHost {
                        ip: ip.clone(),
                        hostname: None,
                        mac: Some(mac.clone()),
                        vendor: lanprobe_core::oui::vendor_for_mac(mac),
                        latency_ms: None,
                    };
                    shared.discovery.upsert(host.clone());
                    shared.emit(
                        "discovery:host",
                        serde_json::to_value(&host).unwrap_or(serde_json::Value::Null),
                    );
                }
            }
        }

        let all_ips: Vec<String> = (first..=last).map(|i| Ipv4Addr::from(i).to_string()).collect();

        // ⚠️ Le débit du scan, pas sa taille, est ce qui casse l'application.
        //
        // Un /16 (65 536 adresses) était lancé par paquets de 128 tirs en vol,
        // chacun jusqu'à 3 tentatives ICMP : la machine épuisait ses sockets,
        // les SURVEILLANCES n'arrivaient plus à émettre, et leurs tirs ratés
        // étaient comptés comme des pannes. L'utilisateur voyait 22 % de perte
        // sur des cibles parfaitement joignables et croyait son réseau en
        // cause — alors que c'était l'outil de diagnostic qui se sabordait.
        //
        // On ne limite donc PAS l'étendue autorisée : on garde de la marge.
        // Un /16 qui met plusieurs minutes sans rien gêner vaut mieux qu'un
        // /16 qui paralyse tout en trente secondes. Les surveillances sont la
        // mesure ; le scan n'est qu'un inventaire, et un inventaire ne doit
        // jamais faire mentir une mesure.
        #[cfg(target_os = "windows")]
        let base_chunk = 32usize;
        #[cfg(not(target_os = "windows"))]
        let base_chunk = 64usize;
        // Au-delà d'un /24, on se serre encore : c'est là que la saturation
        // devient certaine plutôt que probable.
        let chunk_size = if all_ips.len() > 256 { base_chunk / 4 } else { base_chunk }.max(8);

        for chunk in all_ips.chunks(chunk_size) {
            if cancel.load(Ordering::SeqCst) { break; }
            let mut handles = vec![];
            for ip in chunk {
                let ip = ip.clone();
                let arp_mac = arp_initial.get(&ip).cloned();
                let shared_c = shared.clone();
                handles.push(tokio::spawn(async move {
                    let latency = ping_once_fast_retry(&ip, src, 3).await;
                    if let Some(lat) = latency {
                        if arp_mac.is_none() {
                            let hostname = get_hostname(&ip).await;
                            let host = DiscoveredHost {
                                ip: ip.clone(),
                                hostname,
                                mac: None,
                                vendor: None,
                                latency_ms: Some(lat),
                            };
                            shared_c.discovery.upsert(host.clone());
                            shared_c.emit(
                                "discovery:host",
                                serde_json::to_value(&host).unwrap_or(serde_json::Value::Null),
                            );
                        } else {
                            shared_c.discovery.update_latency(&ip, lat);
                            shared_c.emit(
                                "discovery:host_latency",
                                serde_json::json!({ "ip": ip, "latency_ms": lat }),
                            );
                        }
                    }
                }));
            }
            for h in handles { let _ = h.await; }
        }

        if cancel.load(Ordering::SeqCst) {
            shared.emit("discovery:done", serde_json::Value::Null);
            return;
        }

        let arp_after = read_arp_table(scan_iface.as_ref()).await;
        for (ip, mac) in &arp_after {
            if arp_initial.contains_key(ip) { continue; }
            let ip_parsed: Option<u32> = ip.split('.').fold(Some(0u32), |acc, p| {
                acc.and_then(|a| p.parse::<u8>().ok().map(|b| (a << 8) | b as u32))
            });
            if let Some(ip_int) = ip_parsed {
                if ip_int >= first && ip_int <= last {
                    shared.discovery.update_mac(ip, mac.clone());
                    shared.emit(
                        "discovery:host_mac",
                        serde_json::json!({
                            "ip": ip,
                            "mac": mac,
                            "vendor": lanprobe_core::oui::vendor_for_mac(mac),
                        }),
                    );
                }
            }
        }

        shared.emit("discovery:done", serde_json::Value::Null);
        // 🔴 **Le hub apprend aussi les balayages lancés d'ici.** Sans cette
        // ligne, un scan fait depuis cette fenêtre ne partait nulle part :
        // seuls ceux venus d'un ordre du hub ou de l'ordonnanceur étaient
        // publiés. On voyait donc, depuis le téléphone, un inventaire vieux de
        // deux heures pendant que cet écran affichait le bon — et rien
        // n'expliquait l'écart. Constaté le 30/09.
        lanprobe_server::scheduler::publish_discovery(&shared, &cidr).await;
        // Remettre scan_cancel à true (idle) : le scan est terminé normalement.
        shared.scan_cancel.store(true, Ordering::SeqCst);
    });

    Ok(())
}

#[tauri::command]
fn cmd_cancel_scan(state: tauri::State<'_, SharedState>) {
    state.scan_cancel.store(true, Ordering::SeqCst);
    state.emit("discovery:done", serde_json::Value::Null);
}

#[tauri::command]
async fn cmd_scan_ports(ip: String, ports: Option<Vec<u16>>, profile_id: Option<String>, state: tauri::State<'_, SharedState>) -> Result<Vec<PortResult>, String> {
    let src = resolve_src_strict(state.inner())?;
    state.portscan.mark_in_progress(&ip, profile_id.clone());
    state.emit("portscan:update", serde_json::json!({
        "ip": ip, "in_progress": true, "profile_id": profile_id,
    }));
    let results = scan_ports(&ip, src, ports).await;
    let now = now_secs();
    let entry = state.portscan.set_tcp(&ip, results.clone(), now, profile_id);
    state.emit("portscan:update", serde_json::to_value(&entry).unwrap_or(serde_json::json!({})));
    // 🔴 Le hub apprend aussi les scans lancés d'ici — même défaut que la
    // découverte, même correction.
    lanprobe_server::scheduler::publish_ports(state.inner(), &ip).await;
    Ok(results)
}

#[tauri::command]
async fn cmd_scan_udp_ports(ip: String, ports: Option<Vec<u16>>, state: tauri::State<'_, SharedState>) -> Result<Vec<PortResult>, String> {
    let src = resolve_src_strict(state.inner())?;
    let results = scan_udp_ports(&ip, src, ports).await;
    let now = now_secs();
    let entry = state.portscan.set_udp(&ip, results.clone(), now);
    state.emit("portscan:update", serde_json::to_value(&entry).unwrap_or(serde_json::json!({})));
    // ⚠️ L'UDP republie la machine entière, TCP compris : le rapport porte
    // l'état complet d'une machine, pas un delta.
    lanprobe_server::scheduler::publish_ports(state.inner(), &ip).await;
    Ok(results)
}

#[tauri::command]
fn cmd_get_portscan_snapshot(state: tauri::State<'_, SharedState>) -> Vec<lanprobe_server::state::PortScanEntry> {
    state.portscan.snapshot()
}

#[tauri::command]
fn cmd_clear_portscan_entry(ip: String, state: tauri::State<'_, SharedState>) -> Result<(), String> {
    state.portscan.remove(&ip);
    state.emit("portscan:removed", serde_json::json!({ "ip": ip }));
    Ok(())
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Un relevé tel que la fenêtre l'envoie.
///
/// 🔴 `alive` est un `Option<bool>` comme dans `PingSample` : absent ou nul, le
/// relevé est **indéterminé**, et il traverse l'IPC tel quel. On ne fabrique
/// **jamais** de `Some(false)` — ce serait affirmer « la cible ne répond pas »
/// à partir d'une absence d'information, exactement la faute que `ec83f01` a
/// retirée du cœur.
///
/// ⚠️ Les producteurs d'aujourd'hui écrivent tous le verdict : `ping:tick` et
/// `cmd_get_monitoring_snapshot` portent des `PingResult`, dont le `alive` est
/// un `bool`, et la boucle de `monitor.rs` **saute** un tour plutôt que
/// d'émettre un relevé sans verdict. Ce n'est pas une raison pour un
/// `Some(d.alive)` : le JSON qui traverse l'IPC n'est typé par rien — les types
/// TypeScript de la fenêtre sont des déclarations, pas des garanties — et le
/// jour où l'application relira l'historique du hub (où les points antérieurs
/// au champ `alive` n'en ont pas, cf. `samples_from_flux_csv`), c'est ici que
/// le faux verdict entrerait. Le type doit l'interdire par construction.
#[derive(Deserialize, Default)]
struct PingSampleDto { alive: Option<bool>, latency_ms: Option<u64> }

#[tauri::command]
fn cmd_compute_sla(ip: String, samples: Vec<PingSampleDto>) -> SlaStats {
    let s: Vec<PingSample> = samples.into_iter().map(|d| PingSample { alive: d.alive, latency_ms: d.latency_ms }).collect();
    compute_sla(&ip, &s)
}

#[tauri::command]
async fn cmd_run_speedtest(state: tauri::State<'_, SharedState>) -> Result<SpeedResult, String> {
    let src = resolve_src_strict(state.inner())?;
    let name = state.selected_interface.lock().unwrap_or_else(|p| p.into_inner()).clone();
    // Sur macOS, `name` est le service networksetup ("Wi-Fi") — or Ookla CLI
    // attend l'ifname BSD ("en0"). Sur Linux/Windows `name` est déjà le bon.
    let iface_for_cli = match name {
        Some(ref n) => {
            #[cfg(target_os = "macos")]
            { get_interface_details(n).bsd_name.or(Some(n.clone())) }
            #[cfg(not(target_os = "macos"))]
            { Some(n.clone()) }
        }
        None => None,
    };
    state.speedtest.mark_running();
    state.emit("speedtest:running", serde_json::json!({ "running": true }));
    let cancel = state.speedtest.cancel_handle();
    let res = tokio::select! {
        r = run_speedtest(src, iface_for_cli) => r,
        _ = cancel.notified() => Err("speedtest.errors.cancelled".to_string()),
    };
    match &res {
        Ok(r) => {
            state.speedtest.set(r.clone());
            state.emit("speedtest:result", serde_json::to_value(r).unwrap_or(serde_json::json!({})));
        }
        Err(_) => {
            state.speedtest.mark_stopped();
            state.emit("speedtest:running", serde_json::json!({ "running": false }));
        }
    }
    res
}

#[tauri::command]
async fn cmd_cancel_speedtest(state: tauri::State<'_, SharedState>) -> Result<(), String> {
    state.speedtest.request_cancel();
    state.emit("speedtest:running", serde_json::json!({ "running": false }));
    Ok(())
}

#[tauri::command]
async fn cmd_run_iperf3(server: String, state: tauri::State<'_, SharedState>) -> Result<SpeedResult, String> {
    let src = resolve_src_strict(state.inner())?;
    state.speedtest.mark_running();
    state.emit("speedtest:running", serde_json::json!({ "running": true }));
    let cancel = state.speedtest.cancel_handle();
    let res = tokio::select! {
        r = run_iperf3(&server, src) => r,
        _ = cancel.notified() => Err("speedtest.errors.cancelled".to_string()),
    };
    match &res {
        Ok(r) => {
            state.speedtest.set(r.clone());
            state.emit("speedtest:result", serde_json::to_value(r).unwrap_or(serde_json::json!({})));
        }
        Err(_) => {
            state.speedtest.mark_stopped();
            state.emit("speedtest:running", serde_json::json!({ "running": false }));
        }
    }
    res
}

#[tauri::command]
fn cmd_get_speedtest_snapshot(state: tauri::State<'_, SharedState>) -> serde_json::Value {
    serde_json::json!({
        "latest": state.speedtest.snapshot(),
        "running": state.speedtest.is_running(),
    })
}

#[tauri::command]
fn cmd_get_internet_status(state: tauri::State<'_, SharedState>) -> Option<InternetTick> {
    state.internet.snapshot()
}

#[tauri::command]
fn cmd_reset_internet_monitor(state: tauri::State<'_, SharedState>) {
    state.internet.reset();
}

#[tauri::command]
async fn cmd_get_public_ip(state: tauri::State<'_, SharedState>) -> Result<PublicIpInfo, String> {
    let src = resolve_src_strict(state.inner())?;
    get_public_ip(src).await
}

/// Ouvre une URL dans le navigateur par défaut. Tauri v2 bloque la
/// navigation externe depuis les `<a target="_blank">`, on passe donc
/// par la commande système.
#[tauri::command]
fn cmd_open_url(url: String) -> Result<(), String> {
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err("URL non autorisée".into());
    }
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("cmd")
            .args(["/C", "start", "", &url])
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(&url)
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    #[cfg(target_os = "linux")]
    {
        std::process::Command::new("xdg-open")
            .arg(&url)
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

// ── Sauvegarde des profils au hub (contrat § 16) ───────────────────────────

/// Dépose au hub la configuration locale — profils réseau, profils de scan.
///
/// ⚠️ Le hub ne s'en sert pas et ne l'affiche pas : les profils servent en
/// local, devant la machine. Il les garde, ils partent dans ses sauvegardes,
/// et une machine réinstallée les retrouve à son ré-enrôlement.
///
/// Rend `Ok(false)` quand la sonde n'est rattachée à aucun hub : ce n'est pas
/// une erreur, c'est le cas d'une sonde qui fonctionne seule.
#[tauri::command]
async fn cmd_hub_push_config(
    config: serde_json::Value,
    state: tauri::State<'_, SharedState>,
) -> Result<bool, String> {
    let config_dir = lanprobe_server::default_config_dir();
    let key = lanprobe_server::secrets::load_or_create_key(&config_dir)?;
    let shared = (**state.inner()).clone();
    if !lanprobe_server::hub::load(&shared).is_enrolled() {
        return Ok(false);
    }
    lanprobe_server::hub::upload_config(&shared, &key, config).await?;
    Ok(true)
}

/// Configuration rendue par le hub au dernier enrôlement, s'il en gardait une.
///
/// ⚠️ Consommée une seule fois. La relire à chaque démarrage écraserait ce que
/// quelqu'un vient de régler devant l'écran.
#[tauri::command]
fn cmd_hub_take_restored_config(
    state: tauri::State<'_, SharedState>,
) -> Option<serde_json::Value> {
    lanprobe_server::hub::take_restored_config(state.inner())
}

// ── Rattachement à un hub ──────────────────────────────────────────────────

#[derive(serde::Deserialize)]
struct HubEnrollArgs {
    url: String,
    /// Facultatif : vide, c'est le hub qui nomme la sonde.
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    password: Option<String>,
    #[serde(default)]
    site: Option<String>,
    #[serde(default)]
    allow_self_signed: bool,
    /// Empreinte confirmée par l'opérateur. Vide au premier essai : c'est le
    /// hub qui, en échouant, fait apparaître l'empreinte à confirmer.
    #[serde(default)]
    pin: Option<String>,
}

/// État du rattachement, sans aucun secret : l'interface a besoin de savoir
/// *si* la sonde est rattachée et à quoi, jamais avec quel jeton.
#[tauri::command]
fn cmd_hub_status(state: tauri::State<'_, SharedState>) -> serde_json::Value {
    let cfg = lanprobe_server::hub::load(&state);
    // L'état vient de la boucle de battement de cœur : c'est elle qui sait si
    // le hub répond. La configuration seule dirait « rattachée » d'une sonde
    // révoquée depuis trois jours.
    let live = state.hub.snapshot();
    serde_json::json!({
        "enrolled": cfg.is_enrolled(),
        "url": cfg.url,
        "probe_id": cfg.probe_id,
        "name": cfg.name,
        "site": cfg.site,
        "heartbeat_interval_secs": cfg.heartbeat_interval_secs,
        "state": live.state,
        "last_beat_at": live.last_beat_at,
        "last_error": live.last_error,
        "buffered_points": live.buffered_points,
        // ⚠️ `null` = personne n'a répondu (DNS, TCP, TLS, délai dépassé) ;
        // un code = quelque chose a répondu et a refusé. L'écran ne peut pas
        // deviner la différence depuis le seul message, et l'annoncer comme
        // une panne réseau envoie chercher là où il n'y a rien.
        "refused_status": live.refused_status,
        "last_attempt_at": live.last_attempt_at,
    })
}

/// L'échec vient-il de la vérification du certificat ?
///
/// Sur le texte, faute de mieux : `reqwest` enveloppe l'erreur TLS sans type
/// distinct exploitable. Se tromper ici ne coûte qu'une proposition
/// d'épinglage inutile — aucune vérification n'est relâchée.
fn looks_like_tls_failure(message: &str) -> bool {
    let m = message.to_lowercase();
    [
        "certificate",
        "certificat",
        "tls",
        "self-signed",
        "unknownissuer",
        "invalidcertificate",
    ]
    .iter()
    .any(|needle| m.contains(needle))
}

/// `https://hub:8443/…` → `("hub", 8443)`. `None` hors HTTPS : il n'y a alors
/// aucun certificat à épingler.
fn split_https_authority(url: &str) -> Option<(String, u16)> {
    let rest = url.trim().strip_prefix("https://")?;
    let authority = rest.split(['/', '?']).next()?;
    if let Some(close) = authority.rfind(']') {
        let host = &authority[..=close];
        let port = authority[close + 1..]
            .strip_prefix(':')
            .and_then(|p| p.parse().ok())
            .unwrap_or(443);
        return Some((host.trim_matches(|c| c == '[' || c == ']').to_string(), port));
    }
    match authority.rsplit_once(':') {
        Some((host, port)) if !host.is_empty() => {
            Some((host.to_string(), port.parse().unwrap_or(443)))
        }
        _ => Some((authority.to_string(), 443)),
    }
}

#[tauri::command]
async fn cmd_hub_enroll(
    state: tauri::State<'_, SharedState>,
    args: HubEnrollArgs,
) -> Result<serde_json::Value, String> {
    let config_dir = lanprobe_server::default_config_dir();
    let key = lanprobe_server::secrets::load_or_create_key(&config_dir)?;
    let credentials = match (&args.username, &args.password) {
        (Some(u), Some(p)) => Some((u.as_str(), p.as_str(), args.site.as_deref().unwrap_or(""))),
        _ => None,
    };
    let cfg = match lanprobe_server::hub::enroll(
        &state,
        &key,
        &args.url,
        args.name.as_deref().unwrap_or(""),
        args.code.as_deref(),
        credentials,
        args.allow_self_signed,
        args.pin.as_deref().unwrap_or(""),
    )
    .await
    {
        Ok(cfg) => cfg,
        // 🔴 Le moment où l'opérateur doit décider, pas une panne à afficher
        // sèchement. On relève l'empreinte et on la lui rend, pour qu'il la
        // compare et confirme — plutôt que de le laisser chercher une case
        // « accepter n'importe quoi » et tout désactiver pour de bon.
        Err(e)
            if args.pin.as_deref().unwrap_or("").is_empty()
                && !args.allow_self_signed
                && looks_like_tls_failure(&e) =>
        {
            let Some((host, port)) = split_https_authority(&args.url) else {
                return Err(e);
            };
            let seen = lanprobe_server::tls_pin::capture_fingerprint(&host, port, None)
                .await
                .map_err(|inner| format!("{e} ({inner})"))?;
            return Ok(serde_json::json!({
                "needs_pin": true,
                "host": host,
                "fingerprint": seen,
            }));
        }
        Err(e) => return Err(e),
    };
    Ok(serde_json::json!({
        "probe_id": cfg.probe_id,
        "name": cfg.name,
        "site": cfg.site,
    }))
}

/// Détache la sonde. **Ne supprime aucune mesure** : celles déjà écrites
/// appartiennent au hub, pas à la sonde.
#[tauri::command]
fn cmd_hub_forget(state: tauri::State<'_, SharedState>) -> Result<(), String> {
    lanprobe_server::hub::forget(&state)
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let config_dir = lanprobe_server::default_config_dir();
    let _ = std::fs::create_dir_all(&config_dir);
    let config = Arc::new(lanprobe_server::config::ConfigStore::load(
        lanprobe_server::config::default_config_path(&config_dir),
    ));
    let shared: SharedState = Arc::new(AppState::new(config));
    // ⚠️ AVANT tout démarrage de tâche : le battement, les mesures et le relevé
    // d'IP publique se lient à cette interface. Attendre que la webview la
    // restaure laisserait partir les premiers d'entre eux par la route par
    // défaut, et une mesure sortie par la mauvaise interface est pire qu'une
    // mesure absente — elle a l'air normale.
    if let Some(name) = shared
        .config
        .get()
        .get("selected_interface")
        .and_then(|v| v.as_str())
        .map(str::to_string)
    {
        *shared
            .selected_interface
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(name);
    }
    let shared_for_setup = shared.clone();
    tauri::Builder::default()
        .plugin(tauri_plugin_store::Builder::default().build())
        .manage(shared)
        .setup(move |app| {
            let app_handle = app.handle().clone();
            let shared = shared_for_setup.clone();
            // Forwarder event bus → app.emit. Chaque event publié sur
            // `shared.events` est relayé à la webview Tauri via IPC, en
            // plus d'être diffusé aux WebSockets quand le serveur embarqué
            // tourne. Ça permet au frontend desktop de rester branché sur
            // le même bus que le frontend web.
            let mut rx = shared.events.subscribe();
            let app_handle_forward = app_handle.clone();
            tauri::async_runtime::spawn(async move {
                while let Ok(ev) = rx.recv().await {
                    let _ = app_handle_forward.emit(&ev.event, ev.payload);
                }
            });
            // Monitoring internet : on passe par le bus partagé pour que
            // les clients web voient les mêmes ticks que le desktop.
            let history = shared.internet.clone();
            let iface = shared.selected_interface.clone();
            let events = shared.events.clone();
            tauri::async_runtime::spawn(run_internet_monitor(history, iface, move |tick| {
                let _ = events.send(BroadcastEvent {
                    event: "internet:tick".into(),
                    payload: serde_json::to_value(tick).unwrap_or(serde_json::Value::Null),
                });
            }));
            // Rattachement à un hub : battement de cœur et envoi des mesures.
            // Tant qu'aucun enrôlement n'existe, ces tâches dorment — LanProbe
            // fonctionne exactement comme avant, sans compte ni serveur.
            let hub_state = (*shared).clone();
            let export_state = (*shared).clone();
            let key = lanprobe_server::secrets::load_or_create_key(
                &lanprobe_server::default_config_dir(),
            )
            .ok();
            if let Some(key) = key {
                let status = std::sync::Arc::new(lanprobe_server::hub::WriteStatus::default());
                let key_for_export = key.clone();
                tauri::async_runtime::spawn(lanprobe_server::hub::run(
                    hub_state,
                    key,
                    status.clone(),
                ));
                tauri::async_runtime::spawn(lanprobe_server::influxdb::run(
                    export_state,
                    Some(key_for_export),
                    Some(status),
                ));
            } else {
                eprintln!("clé de scellement indisponible — rattachement à un hub impossible");
            }
            let _ = app_handle;
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            cmd_app_version,
            cmd_install_type,
            cmd_check_permissions,
            cmd_install_permissions,
            cmd_list_interfaces,
            cmd_get_interface_details,
            cmd_set_selected_interface,
            cmd_get_selected_interface,
            cmd_get_discovery_snapshot,
            cmd_clear_discovery,
            cmd_get_monitoring_snapshot,
            cmd_hub_status,
            cmd_hub_push_config,
            cmd_hub_take_restored_config,
            cmd_hub_enroll,
            cmd_hub_forget,
            cmd_config_get,
            cmd_config_set,
            cmd_apply_static,
            cmd_apply_dhcp,
            cmd_start_ping,
            cmd_stop_ping,
            cmd_get_local_network_cidr,
            cmd_scan_network,
            cmd_cancel_scan,
            cmd_scan_ports,
            cmd_scan_udp_ports,
            cmd_get_portscan_snapshot,
            cmd_clear_portscan_entry,
            cmd_compute_sla,
            cmd_run_speedtest,
            cmd_cancel_speedtest,
            cmd_run_iperf3,
            cmd_get_speedtest_snapshot,
            cmd_check_update,
            cmd_apply_update,
            cmd_get_internet_status,
            cmd_reset_internet_monitor,
            cmd_get_public_ip,
            cmd_open_url,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ⚠️ Un relevé que la fenêtre envoie **sans verdict** n'est ni disponible
    /// ni en panne : il est indéterminé, et sort du dénominateur. Le traduire
    /// en `alive: false` affirmerait une panne à partir d'une absence
    /// d'information — la faute que `ec83f01` a retirée du cœur, et qu'il ne
    /// faut pas réintroduire au passage de l'IPC.
    #[test]
    fn un_releve_sans_verdict_ne_devient_pas_une_panne() {
        let samples: Vec<PingSampleDto> =
            serde_json::from_str(r#"[{"latency_ms": 12}, {"alive": null, "latency_ms": null}]"#)
                .expect("le relevé sans verdict doit se lire");
        let stats = cmd_compute_sla("10.0.0.1".to_string(), samples);
        assert_eq!(stats.uptime_pct, None);
        assert_eq!(stats.total_samples, 0);
        assert_eq!(stats.failed_samples, 0);
        assert_eq!(stats.undetermined_samples, 2);
    }

    /// Un verdict annoncé, lui, est transmis tel quel — dans les deux sens.
    #[test]
    fn un_verdict_annonce_est_transmis_tel_quel() {
        let samples: Vec<PingSampleDto> = serde_json::from_str(
            r#"[{"alive": true, "latency_ms": 5}, {"alive": false, "latency_ms": null}]"#,
        )
        .expect("le relevé avec verdict doit se lire");
        let stats = cmd_compute_sla("10.0.0.1".to_string(), samples);
        assert_eq!(stats.uptime_pct, Some(50.0));
        assert_eq!(stats.total_samples, 2);
        assert_eq!(stats.failed_samples, 1);
        assert_eq!(stats.undetermined_samples, 0);
    }
}
