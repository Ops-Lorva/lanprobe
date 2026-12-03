//! État partagé du serveur — équivalent headless de ce que la couche
//! Tauri stocke via `.manage()`. Interface sélectionnée, ping map, historique
//! internet, discovery partagée, monitoring partagé, et le broadcaster
//! d'events pour les WebSockets.
//!
//! Un seul `AppState` est instancié par processus et partagé entre la
//! couche Tauri (commandes `#[tauri::command]`) et le serveur HTTP
//! embarqué quand il tourne — cela permet à un client web de voir les
//! scans lancés depuis le desktop, et inversement.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use lanprobe_core::discovery::DiscoveredHost;
use lanprobe_core::internet::InternetHistory;
use lanprobe_core::ping::PingResult;
use lanprobe_core::ports::PortResult;
use lanprobe_core::speedtest::SpeedResult;
use serde::Serialize;
use tokio::sync::broadcast;

use crate::config::ConfigStore;

pub type SelectedInterface = Arc<Mutex<Option<String>>>;
pub type PingStopMap = Arc<Mutex<HashMap<String, bool>>>;
pub type ScanCancel = Arc<AtomicBool>;

/// Event broadcast à tous les clients WebSocket connectés et, côté
/// desktop, mirroré vers `app.emit()` pour alimenter le frontend Tauri.
#[derive(Debug, Clone, Serialize)]
pub struct BroadcastEvent {
    pub event: String,
    pub payload: serde_json::Value,
}

/// Merge-state des scans réseau : chaque nouveau host (event `discovery:host`
/// ou mise à jour MAC / latence) est fusionné dans une map {ip → host}.
/// Permet à un client fraîchement connecté (web comme desktop) de
/// récupérer d'un seul coup les résultats en cours via un snapshot.
#[derive(Debug, Default)]
pub struct DiscoveryStateInner {
    hosts: Mutex<HashMap<String, DiscoveredHost>>,
}

impl DiscoveryStateInner {
    pub fn clear(&self) {
        if let Ok(mut g) = self.hosts.lock() {
            g.clear();
        }
    }
    pub fn upsert(&self, host: DiscoveredHost) {
        let Ok(mut g) = self.hosts.lock() else { return };
        let entry = g.entry(host.ip.clone()).or_insert_with(|| host.clone());
        if host.hostname.is_some() {
            entry.hostname = host.hostname.clone();
        }
        if host.mac.is_some() {
            entry.mac = host.mac.clone();
        }
        if host.vendor.is_some() {
            entry.vendor = host.vendor.clone();
        }
        if host.latency_ms.is_some() {
            entry.latency_ms = host.latency_ms;
        }
    }
    pub fn update_latency(&self, ip: &str, latency_ms: u64) {
        if let Ok(mut g) = self.hosts.lock() {
            if let Some(h) = g.get_mut(ip) {
                h.latency_ms = Some(latency_ms);
            }
        }
    }
    /// 🔴 **Crée l'entrée si elle manque, au lieu de l'ignorer.**
    ///
    /// Une MAC qui apparaît dans la table ARP APRÈS le balayage désigne une
    /// machine bien réelle : elle existe sur le réseau, elle n'a simplement pas
    /// répondu au ping — un pare-feu local, et c'est le cas le plus courant sur
    /// un poste Windows ou une console de jeu.
    ///
    /// ⚠️ Avant, cette fonction ne mettait à jour qu'une entrée EXISTANTE. Ces
    /// machines-là n'étaient donc jamais enregistrées, alors que l'affichage,
    /// lui, les créait en recevant l'événement. La fenêtre de la sonde montrait
    /// six machines, le hub n'en recevait que quatre, et le téléphone affichait
    /// fidèlement un parc amputé. Constaté le 01/10.
    pub fn update_mac(&self, ip: &str, mac: String) {
        if let Ok(mut g) = self.hosts.lock() {
            let vendor = lanprobe_core::oui::vendor_for_mac(&mac);
            match g.get_mut(ip) {
                Some(h) => {
                    h.vendor = vendor;
                    h.mac = Some(mac);
                }
                None => {
                    g.insert(
                        ip.to_string(),
                        DiscoveredHost {
                            ip: ip.to_string(),
                            hostname: None,
                            mac: Some(mac),
                            vendor,
                            // ⚠️ `None` et pas zéro : elle n'a pas répondu, ce
                            // n'est pas une latence nulle.
                            latency_ms: None,
                        },
                    );
                }
            }
        }
    }
    pub fn snapshot(&self) -> Vec<DiscoveredHost> {
        self.hosts
            .lock()
            .map(|g| g.values().cloned().collect())
            .unwrap_or_default()
    }
}

pub type DiscoveryState = Arc<DiscoveryStateInner>;

/// Ring buffer par IP de tous les samples de ping monitoring. Borné pour
/// ne pas exploser la RAM quand un monitoring tourne pendant des heures.
const MONITOR_MAX_SAMPLES: usize = 3600; // 1 h @ 1s

#[derive(Debug, Default)]
pub struct MonitoringStateInner {
    samples: Mutex<HashMap<String, VecDeque<PingResult>>>,
}

impl MonitoringStateInner {
    pub fn push(&self, result: PingResult) {
        if let Ok(mut g) = self.samples.lock() {
            let q = g.entry(result.ip.clone()).or_default();
            // ⚠️ Rangé par DÉPART, pas par arrivée : plusieurs relevés sont en
            // vol par cible et un relevé muet finit après le suivant. Le
            // dernier de la file est ce que la fenêtre et le hub affichent ;
            // rangé à l'arrivée, l'état clignotait pendant une panne partielle.
            let at = q.partition_point(|s| s.timestamp_ms <= result.timestamp_ms);
            q.insert(at, result);
            while q.len() > MONITOR_MAX_SAMPLES {
                q.pop_front();
            }
        }
    }
    pub fn snapshot(&self) -> HashMap<String, Vec<PingResult>> {
        self.samples
            .lock()
            .map(|g| g.iter().map(|(k, v)| (k.clone(), v.iter().cloned().collect())).collect())
            .unwrap_or_default()
    }
    pub fn clear_ip(&self, ip: &str) {
        if let Ok(mut g) = self.samples.lock() {
            g.remove(ip);
        }
    }
}

pub type MonitoringState = Arc<MonitoringStateInner>;

/// Résultat d'un scan de ports (TCP + UDP) pour une IP donnée, partagé entre
/// le desktop et les clients web : un nouveau client récupère l'état complet
/// au démarrage via `cmd_get_portscan_snapshot`, puis écoute `portscan:update`.
#[derive(Debug, Clone, Serialize, Default)]
pub struct PortScanEntry {
    pub ip: String,
    pub tcp: Vec<PortResult>,
    pub udp: Vec<PortResult>,
    pub timestamp: u64,
    pub profile_id: Option<String>,
    pub in_progress: bool,
}

#[derive(Debug, Default)]
pub struct PortScanStateInner {
    entries: Mutex<HashMap<String, PortScanEntry>>,
}

impl PortScanStateInner {
    pub fn upsert(&self, entry: PortScanEntry) {
        if let Ok(mut g) = self.entries.lock() {
            g.insert(entry.ip.clone(), entry);
        }
    }
    pub fn mark_in_progress(&self, ip: &str, profile_id: Option<String>) {
        if let Ok(mut g) = self.entries.lock() {
            let e = g.entry(ip.to_string()).or_insert_with(|| PortScanEntry {
                ip: ip.to_string(),
                ..Default::default()
            });
            e.in_progress = true;
            if profile_id.is_some() {
                e.profile_id = profile_id;
            }
        }
    }
    pub fn set_tcp(&self, ip: &str, tcp: Vec<PortResult>, timestamp: u64, profile_id: Option<String>) -> PortScanEntry {
        let mut out = PortScanEntry::default();
        if let Ok(mut g) = self.entries.lock() {
            let e = g.entry(ip.to_string()).or_insert_with(|| PortScanEntry {
                ip: ip.to_string(),
                ..Default::default()
            });
            e.tcp = tcp;
            e.timestamp = timestamp;
            e.in_progress = false;
            if profile_id.is_some() {
                e.profile_id = profile_id;
            }
            out = e.clone();
        }
        out
    }
    pub fn set_udp(&self, ip: &str, udp: Vec<PortResult>, timestamp: u64) -> PortScanEntry {
        let mut out = PortScanEntry::default();
        if let Ok(mut g) = self.entries.lock() {
            let e = g.entry(ip.to_string()).or_insert_with(|| PortScanEntry {
                ip: ip.to_string(),
                ..Default::default()
            });
            e.udp = udp;
            e.timestamp = timestamp;
            out = e.clone();
        }
        out
    }
    pub fn remove(&self, ip: &str) {
        if let Ok(mut g) = self.entries.lock() {
            g.remove(ip);
        }
    }
    pub fn snapshot(&self) -> Vec<PortScanEntry> {
        self.entries
            .lock()
            .map(|g| g.values().cloned().collect())
            .unwrap_or_default()
    }
}

pub type PortScanState = Arc<PortScanStateInner>;

/// Dernier résultat de speedtest (Ookla ou iperf3). Un seul slot : les tests
/// sont mutuellement exclusifs et on n'a pas besoin d'historique côté backend
/// (le frontend garde son propre historique local).
#[derive(Debug, Default)]
pub struct SpeedTestStateInner {
    latest: Mutex<Option<SpeedResult>>,
    running: Mutex<bool>,
    cancel: Arc<tokio::sync::Notify>,
}

impl SpeedTestStateInner {
    /// Handle à attendre dans un `tokio::select!` côté commande : quand il est
    /// notifié, on abandonne le future du speedtest (le process est tué via
    /// `kill_on_drop`).
    pub fn cancel_handle(&self) -> Arc<tokio::sync::Notify> {
        self.cancel.clone()
    }
    /// Demande l'annulation du test en cours.
    pub fn request_cancel(&self) {
        self.cancel.notify_waiters();
        self.mark_stopped();
    }
    pub fn set(&self, result: SpeedResult) {
        if let Ok(mut g) = self.latest.lock() {
            *g = Some(result);
        }
        if let Ok(mut r) = self.running.lock() {
            *r = false;
        }
    }
    pub fn mark_running(&self) {
        if let Ok(mut r) = self.running.lock() {
            *r = true;
        }
    }
    pub fn mark_stopped(&self) {
        if let Ok(mut r) = self.running.lock() {
            *r = false;
        }
    }
    pub fn snapshot(&self) -> Option<SpeedResult> {
        self.latest.lock().ok().and_then(|g| g.clone())
    }
    pub fn is_running(&self) -> bool {
        self.running.lock().map(|r| *r).unwrap_or(false)
    }
}

pub type SpeedTestState = Arc<SpeedTestStateInner>;

#[derive(Clone)]
pub struct AppState {
    pub selected_interface: SelectedInterface,
    pub ping_stop: PingStopMap,
    pub scan_cancel: ScanCancel,
    pub internet: Arc<InternetHistory>,
    pub discovery: DiscoveryState,
    pub monitoring: MonitoringState,
    pub portscan: PortScanState,
    pub speedtest: SpeedTestState,
    pub events: broadcast::Sender<BroadcastEvent>,
    pub config: Arc<ConfigStore>,
    /// `true` quand l'état est créé par le binaire `lanprobe-server`, `false`
    /// quand il l'est par le shell Tauri. Sert notamment à savoir qui gère la
    /// mise à jour : l'app desktop la fait elle-même.
    pub is_headless: bool,
    /// Fenêtre pendant laquelle les pings ne sont pas enregistrés dans
    /// l'historique de monitoring — évite les faux outages lors d'un
    /// changement de profil réseau (l'interface est brièvement down).
    pub monitoring_blackout_until: Arc<Mutex<Option<Instant>>>,
    /// État du rattachement à un hub, tenu à jour par la boucle de battement
    /// de cœur et lu par l'interface. Il vit ici parce que c'est la boucle
    /// qui le sait et l'interface qui le montre — elles ne se connaissent pas.
    pub hub: Arc<crate::hub::HubStatus>,
    /// Gestes de surveillance (ajouts, retraits) que le hub n'a pas encore
    /// accusés. Elle vit ici parce que deux mondes y touchent sans se
    /// connaître : la fenêtre qui pose le geste et la boucle de battement qui
    /// l'émet.
    pub monitor_changes: Arc<crate::hub::MonitorChangeQueue>,
}

impl AppState {
    pub fn new(config: Arc<ConfigStore>) -> Self {
        Self::new_with_mode(config, false)
    }
    pub fn new_headless(config: Arc<ConfigStore>) -> Self {
        Self::new_with_mode(config, true)
    }
    fn new_with_mode(config: Arc<ConfigStore>, is_headless: bool) -> Self {
        let (events, _) = broadcast::channel(256);
        Self {
            selected_interface: Arc::new(Mutex::new(None)),
            ping_stop: Arc::new(Mutex::new(HashMap::new())),
            // Initialisé à `true` (idle) : `false` signifie "un scan est en
            // cours", `true` signifie "idle / annulation demandée". Ainsi le
            // scheduler peut utiliser un CAS(true→false) pour détecter
            // atomiquement qu'aucun scan concurrent n'est en cours.
            scan_cancel: Arc::new(AtomicBool::new(true)),
            internet: Arc::new(InternetHistory::default()),
            discovery: Arc::new(DiscoveryStateInner::default()),
            monitoring: Arc::new(MonitoringStateInner::default()),
            portscan: Arc::new(PortScanStateInner::default()),
            speedtest: Arc::new(SpeedTestStateInner::default()),
            events,
            config,
            is_headless,
            monitoring_blackout_until: Arc::new(Mutex::new(None)),
            hub: Arc::new(crate::hub::HubStatus::default()),
            monitor_changes: Arc::new(crate::hub::MonitorChangeQueue::default()),
        }
    }

    /// Pose un blackout sur le monitoring pendant `duration`.
    /// Les pings continuent de tourner mais n'écrivent pas dans l'historique.
    pub fn set_monitoring_blackout(&self, duration: std::time::Duration) {
        if let Ok(mut guard) = self.monitoring_blackout_until.lock() {
            *guard = Some(Instant::now() + duration);
        }
    }

    /// Lève le blackout immédiatement (appelé dès que l'interface est up).
    pub fn clear_monitoring_blackout(&self) {
        if let Ok(mut guard) = self.monitoring_blackout_until.lock() {
            *guard = None;
        }
    }

    /// Retourne `true` si on est dans la fenêtre de blackout.
    pub fn is_monitoring_blackout(&self) -> bool {
        self.monitoring_blackout_until
            .lock()
            .ok()
            .and_then(|g| *g)
            .map(|until| Instant::now() < until)
            .unwrap_or(false)
    }

    /// Remplace la configuration par celle d'un client (la fenêtre de l'app),
    /// et rend ce qui a été effectivement écrit.
    ///
    /// ⚠️ `selected_interface` n'appartient pas au client : la fenêtre renvoie
    /// la configuration entière depuis une copie lue au démarrage, et y
    /// remettait l'interface d'avant. Elle revenait au lancement suivant —
    /// mesures et battement repartaient sur un lien que plus personne n'avait
    /// choisi. La seule valeur qui fait foi est celle en mémoire.
    pub fn put_client_config(&self, value: serde_json::Value) -> Result<serde_json::Value, String> {
        let mut value = value;
        let selected = self
            .selected_interface
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(obj) = value.as_object_mut() {
            obj.insert(
                "selected_interface".into(),
                selected.map_or(serde_json::Value::Null, serde_json::Value::String),
            );
        }
        self.config.put(value.clone())?;
        Ok(value)
    }

    /// Envoie un event JSON sur le bus partagé. Aucun effet si plus
    /// aucun abonné — on avale silencieusement l'erreur.
    pub fn emit(&self, event: &str, payload: serde_json::Value) {
        let _ = self.events.send(BroadcastEvent {
            event: event.into(),
            payload,
        });
    }
}

#[cfg(test)]
mod monitoring_tests {
    use super::*;

    fn sample(timestamp_ms: u64, alive: bool) -> PingResult {
        PingResult {
            ip: "10.0.0.1".into(),
            alive,
            latency_ms: alive.then_some(3),
            timestamp: timestamp_ms / 1000,
            timestamp_ms,
        }
    }

    /// 🔴 Un relevé muet (~2,5 s) finit après celui lancé une seconde plus
    /// tard. Rangé à l'arrivée, le « dernier relevé » lu par le hub et par la
    /// fenêtre était tantôt le vieux rouge, tantôt le récent vert : l'état
    /// clignotait pendant une panne partielle.
    #[test]
    fn a_late_sample_is_filed_by_departure_not_arrival() {
        let state = MonitoringStateInner::default();
        state.push(sample(10_000, true));
        state.push(sample(12_000, true));
        state.push(sample(11_000, false)); // parti avant, arrivé après
        let got: Vec<u64> = state.snapshot()["10.0.0.1"].iter().map(|s| s.timestamp_ms).collect();
        assert_eq!(got, vec![10_000, 11_000, 12_000]);
        assert!(state.snapshot()["10.0.0.1"].last().unwrap().alive, "le plus récent par départ est vert");
    }
}

#[cfg(test)]
mod discovery_tests {
    use super::*;

    /// 🔴 Une MAC vue dans la table ARP **après** le balayage désigne une
    /// machine réelle qui n'a pas répondu au ping — un pare-feu local, le cas
    /// courant d'un poste Windows ou d'une console. Elle doit être enregistrée,
    /// pas ignorée : sinon la fenêtre de la sonde la montre (son affichage, lui,
    /// crée l'entrée) et le hub ne la reçoit jamais. Six machines à l'écran,
    /// quatre sur le téléphone, constaté le 01/10.
    #[test]
    fn une_machine_vue_seulement_par_arp_est_enregistree() {
        let state: DiscoveryState = Arc::new(DiscoveryStateInner::default());
        state.update_mac("10.0.8.80", "9c:6b:00:c8:65:c9".into());

        let found = state.snapshot();
        assert_eq!(found.len(), 1, "la machine vue par ARP a été perdue");
        assert_eq!(found[0].ip, "10.0.8.80");
        assert_eq!(found[0].mac.as_deref(), Some("9c:6b:00:c8:65:c9"));
        // ⚠️ Pas de latence : elle n'a pas répondu. Zéro serait un mensonge.
        assert!(found[0].latency_ms.is_none());
    }

    /// Et elle ne doit pas écraser ce qu'on sait déjà d'une machine qui, elle,
    /// a répondu.
    #[test]
    fn une_machine_qui_a_repondu_garde_sa_latence() {
        let state: DiscoveryState = Arc::new(DiscoveryStateInner::default());
        state.upsert(DiscoveredHost {
            ip: "10.0.8.1".into(),
            hostname: None,
            mac: None,
            vendor: None,
            latency_ms: Some(6),
        });
        state.update_mac("10.0.8.1", "94:2a:6f:f2:fd:ed".into());

        let found = state.snapshot();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].latency_ms, Some(6), "la latence mesurée a été perdue");
        assert_eq!(found[0].mac.as_deref(), Some("94:2a:6f:f2:fd:ed"));
    }
}

#[cfg(test)]
mod selected_interface_tests {
    use super::*;

    fn state(tag: &str) -> AppState {
        AppState::new(Arc::new(ConfigStore::load(std::env::temp_dir().join(format!(
            "lanprobe-state-{tag}-{}.json",
            std::process::id()
        )))))
    }

    #[test]
    fn a_client_config_write_keeps_the_selected_interface() {
        // La fenêtre réécrit la configuration entière depuis une copie lue au
        // démarrage : sans garde, elle y remettait l'interface d'avant, qui
        // revenait au lancement suivant.
        let state = state("client-put");
        *state.selected_interface.lock().unwrap() = Some("Wi-Fi".into());
        let written = state
            .put_client_config(serde_json::json!({
                "selected_interface": "USB 10/100/1G/2.5G/5G LAN",
                "scheduler": {},
            }))
            .unwrap();
        assert_eq!(written["selected_interface"], "Wi-Fi");
        assert_eq!(state.config.get()["selected_interface"], "Wi-Fi");
        assert!(state.config.get().get("scheduler").is_some());
    }

    #[test]
    fn a_client_config_write_without_selection_clears_a_stale_one() {
        let state = state("client-put-none");
        let written = state
            .put_client_config(serde_json::json!({
                "selected_interface": "USB 10/100/1G/2.5G/5G LAN",
            }))
            .unwrap();
        assert_eq!(written["selected_interface"], serde_json::Value::Null);
    }
}
