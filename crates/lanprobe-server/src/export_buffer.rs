//! Tampon des points de mesure en attente d'écriture.
//!
//! Le tampon est la mémoire courte de la sonde entre deux écritures réussies.
//! Il ne se vide **qu'après confirmation** de l'écriture : perdre les points
//! parce que la destination ne répond pas, c'est perdre la trace de
//! l'incident qu'on voudrait analyser.

use std::collections::VecDeque;

/// Un point déjà rendu en Line Protocol, avec l'horodatage **de la mesure**.
/// Le rejeu réutilise cet horodatage : un point réémis doit retomber au bon
/// endroit dans le graphe, pas à l'heure de l'envoi.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BufferedPoint {
    pub ts_ns: u64,
    pub line: String,
}

/// Ce qu'une insertion a fait abandonner. Un tampon qui déborde en silence
/// ment sur la complétude des données : le compte exact est remonté à
/// l'appelant *et* journalisé.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Dropped {
    /// Points jetés parce que le tampon a dépassé sa capacité.
    pub too_many: usize,
    /// Points jetés parce qu'ils dépassaient l'âge maximum.
    pub too_old: usize,
}

impl Dropped {
    pub fn any(&self) -> bool {
        self.too_many > 0 || self.too_old > 0
    }
}

/// Plafond du tampon. Au-delà, les points les plus anciens sont abandonnés
/// — et comptés.
pub const MAX_POINTS: usize = 100_000;
/// Âge maximum d'un point en attente. Un point vieux de plus d'un jour ne
/// décrit plus l'incident qu'on analyse.
pub const MAX_AGE: std::time::Duration = std::time::Duration::from_secs(24 * 3600);

/// Plafond d'un lot, en points. 🔴 Le lot était **tout le tampon** : après
/// quelques heures de coupure, 100 000 points faisaient un corps de ~10 Mo,
/// que le hub refusait en 413 au-delà de 2 Mio — et la sonde renvoyait le même
/// lot chaque minute, pour toujours. Un lot par seconde de 5 000 points vide
/// un tampon plein en une vingtaine de secondes.
pub const MAX_BATCH_POINTS: usize = 5_000;
/// Plafond d'un lot, en octets de corps. Sous les 2 Mio d'un hub déjà déployé
/// avec une marge large, et sous le 1 Mio par défaut d'un nginx placé devant.
/// ⚠️ C'est aussi le délai : la requête a 10 s pour partir, et 512 Kio sur
/// une liaison montante de 1 Mbit/s en prennent déjà 4.
pub const MAX_BATCH_BYTES: usize = 512 * 1024;
/// En dessous, un 413 n'est **pas** une question de taille. Un point fait
/// 100 à 200 octets, le plus gros (un débit Ookla avec son URL) moins d'un
/// Kio, et aucune limite sensée de hub ou de relais ne descend sous 64 Kio
/// (nginx : 1 Mio par défaut). Un 413 sur un corps aussi petit vient d'un
/// relais mal réglé ou d'une panne : repli exponentiel, rien d'allégé, rien
/// d'écarté.
pub const TOO_LARGE_FLOOR: usize = 64 * 1024;
/// Refus en 413 d'un point **seul** avant qu'on l'écarte — et seulement si sa
/// taille est établie comme cause (voir `flush_once`). Retenter tient compte
/// d'un refus passager (un relais qu'on reconfigure) ; au-delà, le point
/// bloquerait toute la file derrière lui.
pub const MAX_TOO_LARGE_REFUSALS: u32 = 3;
/// Lots réussis d'affilée avant de doubler la borne réduite par un 413.
pub const SUCCESSES_BEFORE_GROWTH: u32 = 10;
/// Délai avant de retenter une taille de lot déjà refusée. Sans lui, la
/// borne remonterait à la taille refusée dix lots plus tard : un refus sur
/// onze contre une limite fixe. Dix minutes, c'est au pire six refus par
/// heure — et une limite levée est retrouvée sans redémarrer.
pub const REFUSED_SIZE_QUARANTINE: std::time::Duration = std::time::Duration::from_secs(600);

pub struct ExportBuffer {
    points: VecDeque<BufferedPoint>,
    max_points: usize,
    max_age_ns: u64,
    /// `None` = tampon purement en mémoire (tests, et sonde sans répertoire
    /// de config accessible).
    path: Option<std::path::PathBuf>,
    dirty: bool,
    /// Plafond courant d'un lot en octets : `MAX_BATCH_BYTES`, divisé par
    /// deux à chaque 413, doublé après `SUCCESSES_BEFORE_GROWTH` succès.
    batch_max_bytes: usize,
    /// Succès d'affilée depuis le dernier changement de borne.
    successes: u32,
    /// Dernière taille de lot refusée en 413, et quand. La borne n'y remonte
    /// qu'après `REFUSED_SIZE_QUARANTINE`.
    refused: Option<(usize, std::time::Instant)>,
    /// Plus gros corps accepté depuis le démarrage. Un point seul n'est
    /// écarté pour sa taille que s'il est plus gros que tout ce qui est
    /// passé : sinon, la taille n'est pas la cause du refus.
    largest_accepted: usize,
    /// Refus en 413 du point de tête envoyé seul. Remis à zéro dès que la
    /// tête change.
    head_refusals: u32,
}

impl ExportBuffer {
    /// Tampon sans persistance, aux bornes par défaut.
    pub fn new() -> Self {
        Self::with_limits(MAX_POINTS, MAX_AGE)
    }

    /// Bornes explicites — utilisé par les tests, qui n'ont pas 24 h.
    pub fn with_limits(max_points: usize, max_age: std::time::Duration) -> Self {
        Self {
            points: VecDeque::new(),
            max_points,
            max_age_ns: max_age.as_nanos().min(u64::MAX as u128) as u64,
            path: None,
            dirty: false,
            batch_max_bytes: MAX_BATCH_BYTES,
            successes: 0,
            refused: None,
            largest_accepted: 0,
            head_refusals: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.points.len()
    }

    pub fn is_empty(&self) -> bool {
        self.points.is_empty()
    }

    /// Ajoute une ligne Line Protocol. `now_ns` sert uniquement à mesurer
    /// l'âge des points déjà en attente.
    pub fn push_at(&mut self, line: String, now_ns: u64) -> Dropped {
        let ts_ns = timestamp_of(&line).unwrap_or(now_ns);
        self.points.push_back(BufferedPoint { ts_ns, line });
        self.dirty = true;
        self.enforce_bounds(now_ns)
    }

    /// Le lot prêt à partir : le nombre de points et le corps de la requête.
    ///
    /// Les plus anciens d'abord, au plus `MAX_BATCH_POINTS` points et
    /// `batch_max_bytes` octets. Le point de tête part toujours, même plus
    /// gros que la borne : sinon il ne partirait jamais, et rien derrière lui.
    pub fn batch(&self) -> Option<(usize, String)> {
        let mut points = self.points.iter();
        let mut body = points.next()?.line.clone();
        let mut count = 1;
        for p in points {
            if count == MAX_BATCH_POINTS || body.len() + 1 + p.line.len() > self.batch_max_bytes {
                break;
            }
            body.push('\n');
            body.push_str(&p.line);
            count += 1;
        }
        Some((count, body))
    }

    /// Confirme l'écriture des `count` points les plus anciens — eux seuls
    /// quittent le tampon. Les points arrivés pendant l'écriture restent.
    pub fn confirm(&mut self, count: usize) {
        let count = count.min(self.points.len());
        if count > 0 {
            self.points.drain(0..count);
            self.dirty = true;
            self.head_refusals = 0;
        }
    }

    /// Plafond courant d'un lot, en octets.
    pub fn batch_limit(&self) -> usize {
        self.batch_max_bytes
    }

    /// Un lot de `body_len` octets a été refusé comme trop volumineux : les
    /// suivants feront au plus la moitié, et cette taille n'est pas retentée
    /// avant `REFUSED_SIZE_QUARANTINE`. Le plancher est le point seul, que
    /// `batch` envoie quelle que soit la borne.
    pub fn record_too_large(&mut self, body_len: usize, now: std::time::Instant) {
        self.batch_max_bytes = (body_len / 2).max(1);
        self.refused = Some((body_len, now));
        self.successes = 0;
    }

    /// Un lot de `body_len` octets est passé. Après `SUCCESSES_BEFORE_GROWTH`
    /// succès, la borne double, jusqu'à `MAX_BATCH_BYTES` — sauf à atteindre
    /// une taille refusée il y a moins de `REFUSED_SIZE_QUARANTINE`.
    pub fn record_success(&mut self, body_len: usize, now: std::time::Instant) {
        self.largest_accepted = self.largest_accepted.max(body_len);
        if self.batch_max_bytes >= MAX_BATCH_BYTES {
            return;
        }
        self.successes += 1;
        if self.successes < SUCCESSES_BEFORE_GROWTH {
            return;
        }
        let next = (self.batch_max_bytes * 2).min(MAX_BATCH_BYTES);
        let too_soon = self.refused.is_some_and(|(size, at)| {
            next >= size && now.saturating_duration_since(at) < REFUSED_SIZE_QUARANTINE
        });
        if !too_soon {
            self.batch_max_bytes = next;
            self.successes = 0;
        }
    }

    /// La taille de ce point seul, refusé en 413, est-elle **établie** comme
    /// la cause ? Il faut qu'il dépasse le plancher, et qu'il soit plus gros
    /// que tout corps déjà accepté. Un relais qui refuse tout ne remplit
    /// jamais la seconde condition pour un point ordinaire.
    fn too_large_is_established(&self, body_len: usize) -> bool {
        body_len > TOO_LARGE_FLOOR && self.largest_accepted > 0 && body_len > self.largest_accepted
    }

    /// Compte un refus du point de tête envoyé seul ; rend le total.
    fn refuse_head(&mut self) -> u32 {
        self.head_refusals += 1;
        self.head_refusals
    }

    /// Écarte le point de tête — réservé au point que la destination refuse
    /// seul, de façon répétée. Toujours journalisé par l'appelant.
    fn drop_head(&mut self) -> Option<BufferedPoint> {
        let head = self.points.pop_front();
        if head.is_some() {
            self.dirty = true;
            self.head_refusals = 0;
        }
        head
    }

    /// Chemin du tampon persistant dans le répertoire de config.
    pub fn default_path(config_dir: &std::path::Path) -> std::path::PathBuf {
        config_dir.join("buffer.ndjson")
    }

    /// Ouvre un tampon adossé à `path`, en relisant ce qu'une exécution
    /// précédente y a laissé. Une coupure de courant pendant l'incident ne
    /// doit pas effacer la trace de l'incident.
    pub fn open_at(path: std::path::PathBuf, now_ns: u64) -> Self {
        Self::open_with_limits_at(path, MAX_POINTS, MAX_AGE, now_ns)
    }

    pub fn open_with_limits_at(
        path: std::path::PathBuf,
        max_points: usize,
        max_age: std::time::Duration,
        now_ns: u64,
    ) -> Self {
        let mut buf = Self::with_limits(max_points, max_age);
        buf.points = read_ndjson(&path);
        buf.path = Some(path);
        let restored = buf.points.len();
        let dropped = buf.enforce_bounds(now_ns);
        // Le rechargement ne salit le tampon que s'il en a jeté : sinon le
        // fichier décrit déjà exactement ce qu'on a en mémoire.
        buf.dirty = dropped.any();
        if restored > 0 {
            tracing::info!(
                "tampon d'export : {} points repris du disque ({} abandonnés)",
                buf.points.len(),
                dropped.too_old + dropped.too_many
            );
        }
        buf
    }

    /// `true` quand le contenu en mémoire diffère du fichier.
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Réécrit le fichier — atomiquement, pour ne jamais laisser un tampon
    /// tronqué derrière un arrêt brutal.
    pub fn persist(&mut self) -> Result<(), String> {
        let Some(path) = self.path.clone() else {
            self.dirty = false;
            return Ok(());
        };
        let mut body = String::new();
        for p in &self.points {
            body.push_str(&serde_json::json!({ "ts_ns": p.ts_ns, "line": p.line }).to_string());
            body.push('\n');
        }
        let tmp = path.with_extension("ndjson.tmp");
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        std::fs::write(&tmp, body).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
        self.dirty = false;
        Ok(())
    }

    /// Abandonne tout ce qui est en attente. Réservé au cas où l'utilisateur
    /// coupe lui-même l'export : une panne, elle, ne fait jamais oublier.
    pub fn discard_all(&mut self) {
        if !self.points.is_empty() {
            tracing::info!(
                "export désactivé : {} points en attente abandonnés",
                self.points.len()
            );
        }
        self.points.clear();
        self.dirty = true;
        self.head_refusals = 0;
    }

    /// Applique les deux bornes et journalise ce qui a été abandonné.
    fn enforce_bounds(&mut self, now_ns: u64) -> Dropped {
        let mut dropped = Dropped::default();

        let cutoff = now_ns.saturating_sub(self.max_age_ns);
        while let Some(front) = self.points.front() {
            if front.ts_ns < cutoff {
                self.points.pop_front();
                dropped.too_old += 1;
            } else {
                break;
            }
        }
        if self.points.len() > self.max_points {
            dropped.too_many = self.points.len() - self.max_points;
            self.points.drain(0..dropped.too_many);
        }
        if dropped.any() {
            self.head_refusals = 0;
        }

        if dropped.too_old > 0 {
            tracing::warn!(
                "tampon d'export : {} points au-delà de {} h abandonnés",
                dropped.too_old,
                self.max_age_ns / 3_600_000_000_000
            );
        }
        if dropped.too_many > 0 {
            tracing::warn!(
                "tampon d'export plein ({} points) : {} points les plus anciens abandonnés",
                self.max_points,
                dropped.too_many
            );
        }
        dropped
    }
}

impl Default for ExportBuffer {
    fn default() -> Self {
        Self::new()
    }
}

/// Lit l'horodatage en fin de ligne Line Protocol (`… champs <ts_ns>`).
fn timestamp_of(line: &str) -> Option<u64> {
    line.rsplit(' ').next()?.parse().ok()
}

/// Relit le fichier de tampon. Une ligne illisible est ignorée : mieux vaut
/// rejouer ce qui reste lisible que refuser de démarrer.
fn read_ndjson(path: &std::path::Path) -> VecDeque<BufferedPoint> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return VecDeque::new();
    };
    let mut points = VecDeque::new();
    let mut illisibles = 0usize;
    for line in raw.lines() {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<serde_json::Value>(line) {
            Ok(v) => match (v["ts_ns"].as_u64(), v["line"].as_str()) {
                (Some(ts_ns), Some(l)) => points.push_back(BufferedPoint {
                    ts_ns,
                    line: l.to_string(),
                }),
                _ => illisibles += 1,
            },
            Err(_) => illisibles += 1,
        }
    }
    if illisibles > 0 {
        tracing::warn!("tampon d'export : {illisibles} lignes illisibles ignorées à la relecture");
    }
    points
}

// ── Repli ──────────────────────────────────────────────────────────────────

/// Délai après le premier échec.
pub const BACKOFF_BASE: std::time::Duration = std::time::Duration::from_secs(1);
/// Plafond du repli : au pire une tentative par minute. Retenter chaque
/// seconde contre une destination morte n'aide personne et remplit les logs.
pub const BACKOFF_MAX: std::time::Duration = std::time::Duration::from_secs(60);

/// Repli exponentiel plafonné entre deux tentatives d'écriture.
#[derive(Debug, Default)]
pub struct Backoff {
    delay: std::time::Duration,
    next_attempt: Option<std::time::Instant>,
}

impl Backoff {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn delay(&self) -> std::time::Duration {
        self.delay
    }

    /// `true` quand l'échéance du repli est passée.
    pub fn ready_at(&self, now: std::time::Instant) -> bool {
        match self.next_attempt {
            Some(t) => now >= t,
            None => true,
        }
    }

    /// Enregistre un échec et rend le nouveau délai.
    pub fn record_failure_at(&mut self, now: std::time::Instant) -> std::time::Duration {
        self.delay = if self.delay.is_zero() {
            BACKOFF_BASE
        } else {
            (self.delay * 2).min(BACKOFF_MAX)
        };
        self.next_attempt = Some(now + self.delay);
        self.delay
    }

    /// Une écriture a réussi : on repart à la cadence nominale.
    pub fn reset(&mut self) {
        self.delay = std::time::Duration::ZERO;
        self.next_attempt = None;
    }
}

// ── Écriture ───────────────────────────────────────────────────────────────

/// Destination d'un lot de points. Abstrait InfluxDB et le hub, et permet de
/// tester la boucle d'envoi sans réseau.
pub trait PointWriter {
    fn write_points(&self, body: String) -> impl Future<Output = Result<(), WriteError>> + Send;
}

/// Pourquoi une écriture a échoué. Le 413 est mis à part : réessayer le même
/// lot après un repli n'y change rien, il faut un lot plus petit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteError {
    /// La destination refuse le corps comme trop volumineux (413).
    TooLarge(String),
    /// Toute autre panne : réseau, hub, Influx. Le repli s'applique.
    Other(String),
}

impl std::fmt::Display for WriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WriteError::TooLarge(e) | WriteError::Other(e) => f.write_str(e),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum FlushOutcome {
    /// Rien à envoyer, ou repli en cours : la destination n'a pas été sollicitée.
    Skipped,
    /// `n` points confirmés et retirés du tampon.
    Written(usize),
    /// Échec : le tampon garde tout, le repli s'allonge.
    Failed(String),
    /// `n` points écartés sans avoir été écrits : un point que la
    /// destination refuse seul, `MAX_TOO_LARGE_REFUSALS` fois, comme trop
    /// volumineux — et dont la taille est établie comme cause. Jamais un lot
    /// entier, jamais sur une panne.
    Abandoned(usize),
}

/// Une tentative d'écriture. Le tampon ne perd un point qu'une fois la
/// destination confirmée — jamais avant.
pub async fn flush_once<W: PointWriter>(
    writer: &W,
    buffer: &mut ExportBuffer,
    backoff: &mut Backoff,
    now: std::time::Instant,
) -> FlushOutcome {
    if !backoff.ready_at(now) {
        return FlushOutcome::Skipped;
    }
    let Some((count, body)) = buffer.batch() else {
        return FlushOutcome::Skipped;
    };
    let body_len = body.len();
    let result = writer.write_points(body).await;
    // ⚠️ Un 413 sur un petit corps n'est pas une question de taille : il est
    // traité comme une panne ordinaire. Sans cette règle, un relais qui
    // refusait tout faisait tomber le lot à un point, puis écarter les points
    // un à un — ~610 par heure en recette.
    let result = match result {
        Err(WriteError::TooLarge(e)) if body_len <= TOO_LARGE_FLOOR => Err(WriteError::Other(e)),
        Err(WriteError::TooLarge(e)) if count == 1 && !buffer.too_large_is_established(body_len) => {
            Err(WriteError::Other(e))
        }
        other => other,
    };
    match result {
        Ok(()) => {
            buffer.confirm(count);
            buffer.record_success(body_len, now);
            backoff.reset();
            FlushOutcome::Written(count)
        }
        // Lot de plusieurs points trop gros : on le coupe en deux et on
        // retente à la seconde suivante, sans repli — le hub va bien, c'est
        // le lot qui ne passe pas. Rien n'est retiré du tampon.
        Err(WriteError::TooLarge(e)) if count > 1 => {
            buffer.record_too_large(body_len, now);
            tracing::warn!(
                "lot de {count} points ({body_len} octets) refusé comme trop volumineux ({e}) — lots ramenés à {} octets, aucun point perdu",
                buffer.batch_limit()
            );
            FlushOutcome::Failed(e)
        }
        // Un point seul, plus gros que le plancher et que tout ce qui est
        // déjà passé : après quelques tentatives espacées, on l'écarte
        // plutôt que de bloquer toute la file derrière lui. Ce n'est jamais
        // silencieux : sa taille et son début vont au journal.
        Err(WriteError::TooLarge(e)) => {
            let refusals = buffer.refuse_head();
            if refusals < MAX_TOO_LARGE_REFUSALS {
                let delay = backoff.record_failure_at(now);
                tracing::warn!(
                    "un point de {body_len} octets est refusé comme trop volumineux ({e}), refus {refusals}/{MAX_TOO_LARGE_REFUSALS} — nouvelle tentative dans {} s",
                    delay.as_secs()
                );
                return FlushOutcome::Failed(e);
            }
            if let Some(head) = buffer.drop_head() {
                tracing::warn!(
                    "point de {body_len} octets écarté après {refusals} refus ({e}), non écrit : {}…",
                    head.line.chars().take(120).collect::<String>()
                );
            }
            backoff.reset();
            FlushOutcome::Abandoned(1)
        }
        Err(e) => {
            let delay = backoff.record_failure_at(now);
            tracing::warn!(
                "écriture des mesures refusée ({e}) — {} points conservés, prochaine tentative dans {} s",
                buffer.len(),
                delay.as_secs()
            );
            FlushOutcome::Failed(e.to_string())
        }
    }
}

// ── Tests ──────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const SEC: u64 = 1_000_000_000;

    fn point(ts_ns: u64) -> String {
        format!("ping_latency,host=a,ip=1.2.3.4 alive=true {ts_ns}")
    }

    #[test]
    fn un_lot_non_confirme_reste_dans_le_tampon() {
        let mut buf = ExportBuffer::new();
        buf.push_at(point(1 * SEC), 1 * SEC);
        buf.push_at(point(2 * SEC), 2 * SEC);
        let (count, _body) = buf.batch().expect("un lot est prêt");
        assert_eq!(count, 2);
        // L'écriture a échoué : on ne confirme rien.
        assert_eq!(buf.len(), 2, "aucun point ne doit être perdu");
    }

    #[test]
    fn seuls_les_points_confirmes_quittent_le_tampon() {
        let mut buf = ExportBuffer::new();
        buf.push_at(point(1 * SEC), 1 * SEC);
        buf.push_at(point(2 * SEC), 2 * SEC);
        let (count, _) = buf.batch().unwrap();
        // Un point arrive pendant l'écriture.
        buf.push_at(point(3 * SEC), 3 * SEC);
        buf.confirm(count);
        assert_eq!(buf.len(), 1);
        let (_, body) = buf.batch().unwrap();
        assert_eq!(body, point(3 * SEC));
    }

    #[test]
    fn le_lot_conserve_l_horodatage_de_la_mesure() {
        let mut buf = ExportBuffer::new();
        buf.push_at(point(7 * SEC), 7 * SEC);
        // Le rejeu a lieu bien plus tard : la ligne ne doit pas être re-datée.
        let (_, body) = buf.batch().unwrap();
        assert_eq!(body, point(7 * SEC));
    }

    #[test]
    fn le_debordement_jette_les_plus_anciens_et_les_compte() {
        let mut buf = ExportBuffer::with_limits(3, Duration::from_secs(3600));
        for i in 1..=3 {
            assert_eq!(buf.push_at(point(i * SEC), i * SEC), Dropped::default());
        }
        let dropped = buf.push_at(point(4 * SEC), 4 * SEC);
        assert_eq!(dropped.too_many, 1);
        assert_eq!(buf.len(), 3);
        let (_, body) = buf.batch().unwrap();
        assert!(
            body.starts_with(&point(2 * SEC)),
            "le plus ancien doit partir en premier, pas le plus récent : {body}"
        );
    }

    #[test]
    fn les_points_trop_vieux_sont_jetes_et_comptes() {
        let mut buf = ExportBuffer::with_limits(100, Duration::from_secs(10));
        buf.push_at(point(1 * SEC), 1 * SEC);
        buf.push_at(point(2 * SEC), 2 * SEC);
        // 30 s plus tard : les deux premiers ont dépassé les 10 s.
        let dropped = buf.push_at(point(30 * SEC), 30 * SEC);
        assert_eq!(dropped.too_old, 2);
        assert_eq!(buf.len(), 1);
    }

    fn tmp_path(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lanprobe-buffer-{}-{}",
            tag,
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        dir.join("buffer.ndjson")
    }

    #[test]
    fn le_tampon_est_relu_au_redemarrage() {
        let path = tmp_path("relu");
        let _ = std::fs::remove_file(&path);
        let mut buf = ExportBuffer::open_at(path.clone(), 10 * SEC);
        buf.push_at(point(9 * SEC), 10 * SEC);
        buf.push_at(point(10 * SEC), 10 * SEC);
        buf.persist().unwrap();

        // Redémarrage : rien n'a été écrit vers Influx entre-temps.
        let relu = ExportBuffer::open_at(path, 11 * SEC);
        assert_eq!(relu.len(), 2);
        let (_, body) = relu.batch().unwrap();
        assert_eq!(body, format!("{}\n{}", point(9 * SEC), point(10 * SEC)));
    }

    #[test]
    fn le_rejeu_apres_redemarrage_garde_l_horodatage_de_la_mesure() {
        let path = tmp_path("horodatage");
        let _ = std::fs::remove_file(&path);
        let mut buf = ExportBuffer::open_at(path.clone(), 5 * SEC);
        buf.push_at(point(5 * SEC), 5 * SEC);
        buf.persist().unwrap();

        // Une heure plus tard, le point doit toujours porter sa date d'origine.
        let relu = ExportBuffer::open_at(path, 3605 * SEC);
        let (_, body) = relu.batch().unwrap();
        assert_eq!(body, point(5 * SEC));
    }

    #[test]
    fn le_rechargement_jette_les_points_trop_vieux() {
        let path = tmp_path("vieux");
        let _ = std::fs::remove_file(&path);
        let mut buf =
            ExportBuffer::open_with_limits_at(path.clone(), 100, Duration::from_secs(10), 1 * SEC);
        buf.push_at(point(1 * SEC), 1 * SEC);
        buf.push_at(point(2 * SEC), 2 * SEC);
        buf.persist().unwrap();

        let relu =
            ExportBuffer::open_with_limits_at(path, 100, Duration::from_secs(10), 100 * SEC);
        assert!(relu.is_empty(), "des points d'il y a 100 s ne survivent pas à une borne de 10 s");
    }

    #[test]
    fn la_confirmation_est_persistee() {
        let path = tmp_path("confirm");
        let _ = std::fs::remove_file(&path);
        let mut buf = ExportBuffer::open_at(path.clone(), 1 * SEC);
        buf.push_at(point(1 * SEC), 1 * SEC);
        buf.push_at(point(2 * SEC), 2 * SEC);
        buf.confirm(1);
        buf.persist().unwrap();

        let relu = ExportBuffer::open_at(path, 3 * SEC);
        assert_eq!(relu.len(), 1);
        let (_, body) = relu.batch().unwrap();
        assert_eq!(body, point(2 * SEC));
    }

    #[test]
    fn un_tampon_persiste_n_est_plus_sale() {
        let path = tmp_path("sale");
        let _ = std::fs::remove_file(&path);
        let mut buf = ExportBuffer::open_at(path, 1 * SEC);
        assert!(!buf.is_dirty(), "un tampon neuf est déjà en phase avec son fichier");
        buf.push_at(point(1 * SEC), 1 * SEC);
        assert!(buf.is_dirty());
        buf.persist().unwrap();
        assert!(!buf.is_dirty());
    }

    #[test]
    fn un_fichier_illisible_laisse_le_tampon_vide_au_lieu_de_planter() {
        let path = tmp_path("illisible");
        std::fs::write(&path, "ceci n'est pas du ndjson\n{").unwrap();
        let buf = ExportBuffer::open_at(path, 1 * SEC);
        assert!(buf.is_empty());
    }

    #[test]
    fn abandonner_le_tampon_le_vide_et_le_marque_sale() {
        // Export désactivé par l'utilisateur : c'est un choix explicite, pas
        // une panne — et le disque doit oublier avec la mémoire.
        let path = tmp_path("abandon");
        let _ = std::fs::remove_file(&path);
        let mut buf = ExportBuffer::open_at(path.clone(), 1 * SEC);
        buf.push_at(point(1 * SEC), 1 * SEC);
        buf.persist().unwrap();

        buf.discard_all();
        assert!(buf.is_empty());
        assert!(buf.is_dirty());
        buf.persist().unwrap();

        assert!(ExportBuffer::open_at(path, 2 * SEC).is_empty());
    }

    #[test]
    fn un_tampon_vide_n_a_pas_de_lot() {
        let buf = ExportBuffer::new();
        assert!(buf.is_empty());
        assert!(buf.batch().is_none());
    }

    /// Destination de test : enregistre les corps reçus, refuse les
    /// `failures` premières écritures.
    struct FakeWriter {
        failures: std::sync::Mutex<usize>,
        bodies: std::sync::Mutex<Vec<String>>,
        /// Taille au-delà de laquelle le corps est refusé en 413, comme le
        /// fait un hub déjà déployé au-delà de 2 Mio.
        max_body: Option<usize>,
        /// Un relais mal réglé qui répond 413 à TOUT, quelle que soit la
        /// taille.
        refuse_all: std::sync::atomic::AtomicBool,
    }

    impl FakeWriter {
        fn refusing(failures: usize) -> Self {
            Self {
                failures: std::sync::Mutex::new(failures),
                bodies: std::sync::Mutex::new(Vec::new()),
                max_body: None,
                refuse_all: std::sync::atomic::AtomicBool::new(false),
            }
        }
        fn refuse_everything(&self, on: bool) {
            self.refuse_all.store(on, std::sync::atomic::Ordering::Relaxed);
        }
        fn too_large_above(max_body: usize) -> Self {
            Self {
                max_body: Some(max_body),
                ..Self::refusing(0)
            }
        }
        fn bodies(&self) -> Vec<String> {
            self.bodies.lock().unwrap().clone()
        }
    }

    impl PointWriter for FakeWriter {
        async fn write_points(&self, body: String) -> Result<(), WriteError> {
            let too_large = self.max_body.is_some_and(|max| body.len() > max)
                || self.refuse_all.load(std::sync::atomic::Ordering::Relaxed);
            self.bodies.lock().unwrap().push(body);
            if too_large {
                return Err(WriteError::TooLarge("413 Payload Too Large".to_string()));
            }
            let mut left = self.failures.lock().unwrap();
            if *left > 0 {
                *left -= 1;
                Err(WriteError::Other("influx injoignable".to_string()))
            } else {
                Ok(())
            }
        }
    }

    #[tokio::test]
    async fn une_ecriture_refusee_ne_perd_aucun_point() {
        let writer = FakeWriter::refusing(1);
        let mut buf = ExportBuffer::new();
        buf.push_at(point(1 * SEC), 1 * SEC);
        buf.push_at(point(2 * SEC), 2 * SEC);
        let mut backoff = Backoff::new();

        let out = flush_once(&writer, &mut buf, &mut backoff, std::time::Instant::now()).await;

        assert!(matches!(out, FlushOutcome::Failed(_)), "{out:?}");
        assert_eq!(buf.len(), 2, "le tampon garde tout tant que rien n'est confirmé");
    }

    #[tokio::test]
    async fn une_ecriture_confirmee_retire_le_lot() {
        let writer = FakeWriter::refusing(0);
        let mut buf = ExportBuffer::new();
        buf.push_at(point(1 * SEC), 1 * SEC);
        let mut backoff = Backoff::new();

        let out = flush_once(&writer, &mut buf, &mut backoff, std::time::Instant::now()).await;

        assert_eq!(out, FlushOutcome::Written(1));
        assert!(buf.is_empty());
    }

    #[tokio::test]
    async fn le_rejeu_renvoie_les_lignes_datees_de_la_mesure() {
        let writer = FakeWriter::refusing(1);
        let mut buf = ExportBuffer::new();
        buf.push_at(point(1 * SEC), 1 * SEC);
        let mut backoff = Backoff::new();
        let t0 = std::time::Instant::now();

        flush_once(&writer, &mut buf, &mut backoff, t0).await;
        // Bien plus tard : le repli est écoulé, on rejoue.
        let out = flush_once(&writer, &mut buf, &mut backoff, t0 + Duration::from_secs(120)).await;

        assert_eq!(out, FlushOutcome::Written(1));
        assert_eq!(
            writer.bodies(),
            vec![point(1 * SEC), point(1 * SEC)],
            "le rejeu ne doit pas re-dater le point"
        );
    }

    #[tokio::test]
    async fn le_repli_epargne_la_destination_entre_deux_tentatives() {
        let writer = FakeWriter::refusing(5);
        let mut buf = ExportBuffer::new();
        buf.push_at(point(1 * SEC), 1 * SEC);
        let mut backoff = Backoff::new();
        let t0 = std::time::Instant::now();

        flush_once(&writer, &mut buf, &mut backoff, t0).await;
        let out = flush_once(&writer, &mut buf, &mut backoff, t0 + Duration::from_millis(500)).await;

        assert_eq!(out, FlushOutcome::Skipped);
        assert_eq!(writer.bodies().len(), 1, "la destination ne doit pas être re-sollicitée");
    }

    #[tokio::test]
    async fn un_tampon_vide_ne_sollicite_pas_la_destination() {
        let writer = FakeWriter::refusing(0);
        let mut buf = ExportBuffer::new();
        let mut backoff = Backoff::new();

        let out = flush_once(&writer, &mut buf, &mut backoff, std::time::Instant::now()).await;

        assert_eq!(out, FlushOutcome::Skipped);
        assert!(writer.bodies().is_empty());
    }

    #[tokio::test]
    async fn les_points_arrives_pendant_l_echec_partent_au_rejeu() {
        let writer = FakeWriter::refusing(1);
        let mut buf = ExportBuffer::new();
        buf.push_at(point(1 * SEC), 1 * SEC);
        let mut backoff = Backoff::new();
        let t0 = std::time::Instant::now();

        flush_once(&writer, &mut buf, &mut backoff, t0).await;
        buf.push_at(point(2 * SEC), 2 * SEC);
        let out = flush_once(&writer, &mut buf, &mut backoff, t0 + Duration::from_secs(2)).await;

        assert_eq!(out, FlushOutcome::Written(2));
        assert_eq!(
            writer.bodies()[1],
            format!("{}\n{}", point(1 * SEC), point(2 * SEC))
        );
    }

    // ── Lots bornés ────────────────────────────────────────────────────────

    /// Une ligne de taille réaliste (~100 octets), comme celles d'un
    /// `ping:tick` : c'est l'essentiel d'un tampon plein.
    fn ligne_reelle(i: u64) -> (String, u64) {
        let ts = 1_765_800_000_000_000_000u64 + i * 1_000_000;
        (
            format!(
                "ping_latency,host=PC-ACCUEIL-01,ip=192.168.{}.{} latency_ms={}i,alive=true {ts}",
                i / 256 % 256,
                i % 256,
                i % 900
            ),
            ts,
        )
    }

    fn gros_point(ts_ns: u64, taille: usize) -> String {
        format!("speedtest,host=a result_url=\"{}\" {ts_ns}", "x".repeat(taille))
    }

    #[test]
    fn le_lot_est_borne_en_nombre_et_part_des_plus_anciens() {
        let mut buf = ExportBuffer::new();
        for i in 0..(MAX_BATCH_POINTS as u64 + 10) {
            buf.push_at(point(SEC + i), SEC + i);
        }
        let (count, body) = buf.batch().unwrap();
        assert_eq!(count, MAX_BATCH_POINTS);
        let lines: Vec<&str> = body.lines().collect();
        assert_eq!(lines.len(), count, "le compte rendu doit être celui du corps");
        assert_eq!(lines[0], point(SEC));
        assert_eq!(lines[count - 1], point(SEC + count as u64 - 1));
    }

    #[test]
    fn le_lot_est_borne_en_octets() {
        let mut buf = ExportBuffer::new();
        for i in 0..200 {
            buf.push_at(gros_point(SEC + i, 10_000), SEC + i);
        }
        let (count, body) = buf.batch().unwrap();
        assert!(body.len() <= MAX_BATCH_BYTES, "{} octets", body.len());
        assert!(count > 1 && count < 200, "{count} points");
        assert_eq!(body.lines().count(), count);
        assert!(body.starts_with(&gros_point(SEC, 10_000)));
    }

    #[test]
    fn la_confirmation_d_un_lot_borne_ne_retire_que_ce_lot() {
        let mut buf = ExportBuffer::new();
        for i in 0..(MAX_BATCH_POINTS as u64 + 100) {
            buf.push_at(point(SEC + i), SEC + i);
        }
        let (count, _) = buf.batch().unwrap();
        // Un point naît pendant l'écriture.
        let tard = SEC + MAX_BATCH_POINTS as u64 + 1_000;
        buf.push_at(point(tard), tard);
        buf.confirm(count);

        assert_eq!(buf.len(), 101);
        let (_, body) = buf.batch().unwrap();
        let lines: Vec<&str> = body.lines().collect();
        assert_eq!(lines[0], point(SEC + MAX_BATCH_POINTS as u64));
        assert_eq!(*lines.last().unwrap(), point(tard));
    }

    #[test]
    fn un_point_plus_gros_que_la_borne_part_seul_sans_bloquer() {
        // En tête : il part seul, plutôt que de ne jamais partir.
        let mut buf = ExportBuffer::new();
        buf.push_at(gros_point(SEC, MAX_BATCH_BYTES + 10), SEC);
        buf.push_at(point(2 * SEC), 2 * SEC);
        assert_eq!(buf.batch().unwrap().0, 1);

        // Derrière d'autres : il clôt le lot qui le précède.
        let mut buf = ExportBuffer::new();
        buf.push_at(point(SEC), SEC);
        buf.push_at(gros_point(2 * SEC, MAX_BATCH_BYTES + 10), 2 * SEC);
        let (count, body) = buf.batch().unwrap();
        assert_eq!((count, body), (1, point(SEC)));
    }

    #[tokio::test]
    async fn un_413_reduit_le_lot_au_lieu_de_le_reessayer_a_l_identique() {
        // Un relais devant le hub qui refuse au-delà de 100 Kio.
        let writer = FakeWriter::too_large_above(100 * 1024);
        let mut buf = ExportBuffer::new();
        for i in 0..MAX_BATCH_POINTS as u64 {
            buf.push_at(point(SEC + i), SEC + i);
        }
        let mut backoff = Backoff::new();
        let t0 = std::time::Instant::now();

        let out = flush_once(&writer, &mut buf, &mut backoff, t0).await;
        assert!(matches!(out, FlushOutcome::Failed(_)), "{out:?}");
        assert_eq!(buf.len(), MAX_BATCH_POINTS, "un lot refusé ne perd aucun point");

        // La tentative suivante, une seconde plus tard, envoie moitié moins.
        let out = flush_once(&writer, &mut buf, &mut backoff, t0 + Duration::from_secs(1)).await;
        let bodies = writer.bodies();
        assert_eq!(bodies.len(), 2, "le 413 ne doit pas imposer le repli d'une panne");
        assert!(bodies[1].len() <= bodies[0].len() / 2, "{out:?}");

        // Et la file finit par se vider, sans un point perdu.
        let mut t = t0 + Duration::from_secs(1);
        let mut written = 0;
        for _ in 0..200 {
            t += Duration::from_secs(1);
            if let FlushOutcome::Written(n) = flush_once(&writer, &mut buf, &mut backoff, t).await {
                written += n;
            }
            if buf.is_empty() {
                break;
            }
        }
        assert!(buf.is_empty(), "{} points restent", buf.len());
        let refused = writer.bodies().iter().filter(|b| b.len() > 100 * 1024).count();
        assert_eq!(written, MAX_BATCH_POINTS);
        assert!(refused <= 2, "{refused} lots refusés : la réduction doit durer");
    }

    #[tokio::test]
    async fn un_proxy_qui_refuse_tout_pendant_une_heure_ne_fait_perdre_aucun_point() {
        // 🔴 Mesuré en recette : derrière un nginx qui répond 413 à tout, le
        // lot tombait à un point, puis chaque point était écarté après trois
        // refus — ~610 points détruits par heure. Un 413 sur un point de
        // ~100 octets n'est pas une question de taille : c'est une panne.
        let writer = FakeWriter::refusing(0);
        let mut buf = ExportBuffer::new();
        let mut backoff = Backoff::new();
        let mut t = std::time::Instant::now();
        // La destination a accepté des lots avant la panne : c'est le cas
        // le plus traître, celui où l'on croit savoir ce qui passe.
        let mut ts = SEC;
        for _ in 0..100 {
            buf.push_at(point(ts), ts);
            ts += 1;
        }
        assert_eq!(flush_once(&writer, &mut buf, &mut backoff, t).await, FlushOutcome::Written(100));

        writer.refuse_everything(true);
        for _ in 0..10_000 {
            buf.push_at(point(ts), ts);
            ts += 1;
        }
        let pushed = buf.len();
        let mut outcomes = Vec::new();
        // Une heure, une tentative par seconde, et une mesure par seconde.
        for _ in 0..3_600 {
            t += Duration::from_secs(1);
            buf.push_at(point(ts), ts);
            ts += 1;
            outcomes.push(flush_once(&writer, &mut buf, &mut backoff, t).await);
        }

        assert!(
            !outcomes.iter().any(|o| matches!(o, FlushOutcome::Abandoned(_) | FlushOutcome::Written(_))),
            "{:?}",
            outcomes.iter().filter(|o| **o != FlushOutcome::Skipped).take(30).collect::<Vec<_>>()
        );
        assert_eq!(buf.len(), pushed + 3_600, "une panne ne fait jamais oublier");
        // Et le repli s'applique : pas une requête par seconde pendant une heure.
        assert!(writer.bodies().len() < 120, "{} requêtes", writer.bodies().len());

        // La panne levée, tout part.
        writer.refuse_everything(false);
        for _ in 0..600 {
            t += Duration::from_secs(1);
            flush_once(&writer, &mut buf, &mut backoff, t).await;
            if buf.is_empty() {
                break;
            }
        }
        assert!(buf.is_empty(), "{} points restent", buf.len());
    }

    #[tokio::test]
    async fn un_point_de_quelques_kio_refuse_en_413_n_est_jamais_ecarte() {
        // Sous le plancher, un 413 ne prouve rien sur la taille : repli,
        // et le point attend.
        let writer = FakeWriter::too_large_above(1_000);
        let mut buf = ExportBuffer::new();
        buf.push_at(gros_point(SEC, 5_000), SEC);
        buf.push_at(point(2 * SEC), 2 * SEC);
        let mut backoff = Backoff::new();

        let mut t = std::time::Instant::now();
        for _ in 0..50 {
            let out = flush_once(&writer, &mut buf, &mut backoff, t).await;
            assert!(!matches!(out, FlushOutcome::Abandoned(_)), "{out:?}");
            t += Duration::from_secs(120);
        }
        assert_eq!(buf.len(), 2);
    }

    #[tokio::test]
    async fn une_ligne_geante_au_milieu_du_tampon_est_ecartee_et_le_reste_passe() {
        let writer = FakeWriter::too_large_above(2 * 1024 * 1024);
        let mut buf = ExportBuffer::new();
        let geant = gros_point(10_000 * SEC, 5 * 1024 * 1024);
        for i in 0..20_000u64 {
            if i == 10_000 {
                buf.push_at(geant.clone(), 10_000 * SEC);
            }
            buf.push_at(point(SEC + i * SEC), SEC + i * SEC);
        }
        let mut backoff = Backoff::new();

        let mut t = std::time::Instant::now();
        let mut outcomes = Vec::new();
        for _ in 0..600 {
            outcomes.push(flush_once(&writer, &mut buf, &mut backoff, t).await);
            t += Duration::from_secs(1);
            if buf.is_empty() {
                break;
            }
        }

        assert!(buf.is_empty(), "la file est restée bloquée, {} points", buf.len());
        assert_eq!(
            outcomes.iter().filter(|o| **o == FlushOutcome::Abandoned(1)).count(),
            1,
            "seule la ligne géante est écartée"
        );
        let bodies = writer.bodies();
        assert_eq!(
            bodies.iter().filter(|b| **b == geant).count() as u32,
            MAX_TOO_LARGE_REFUSALS,
            "le point est retenté avant d'être écarté"
        );
        let accepted: usize = bodies
            .iter()
            .filter(|b| b.len() <= 2 * 1024 * 1024)
            .map(|b| b.lines().count())
            .sum();
        assert_eq!(accepted, 20_000, "tout le reste est passé");
    }

    #[test]
    fn la_borne_remonte_apres_des_succes_sans_retenter_trop_tot_la_taille_refusee() {
        let mut buf = ExportBuffer::new();
        let t0 = std::time::Instant::now();
        buf.record_too_large(MAX_BATCH_BYTES, t0);
        assert_eq!(buf.batch_limit(), MAX_BATCH_BYTES / 2);

        // Des succès tout de suite : la borne ne remonte pas jusqu'à la
        // taille refusée — ce serait un refus sur deux.
        for i in 0..100 {
            buf.record_success(1_000, t0 + Duration::from_secs(i));
        }
        assert_eq!(buf.batch_limit(), MAX_BATCH_BYTES / 2);

        // Bien plus tard, elle y retourne.
        let later = t0 + REFUSED_SIZE_QUARANTINE + Duration::from_secs(1);
        for i in 0..SUCCESSES_BEFORE_GROWTH {
            buf.record_success(1_000, later + Duration::from_secs(i as u64));
        }
        assert_eq!(buf.batch_limit(), MAX_BATCH_BYTES);
    }

    #[test]
    fn la_borne_remonte_par_paliers_apres_un_413_passager() {
        // Un refus passager a fait tomber la borne bas : elle ne reste pas à
        // un point par seconde jusqu'au redémarrage.
        let mut buf = ExportBuffer::new();
        let t0 = std::time::Instant::now();
        buf.record_too_large(128 * 1024, t0);
        assert_eq!(buf.batch_limit(), 64 * 1024);

        let mut t = t0 + REFUSED_SIZE_QUARANTINE + Duration::from_secs(1);
        let mut paliers = vec![buf.batch_limit()];
        for _ in 0..(SUCCESSES_BEFORE_GROWTH * 10) {
            t += Duration::from_secs(1);
            buf.record_success(1_000, t);
            if *paliers.last().unwrap() != buf.batch_limit() {
                paliers.push(buf.batch_limit());
            }
        }
        assert_eq!(paliers, vec![64 * 1024, 128 * 1024, 256 * 1024, MAX_BATCH_BYTES]);
    }

    #[tokio::test]
    async fn un_tampon_plein_se_vide_en_lots_face_a_un_hub_limite_a_2_mio() {
        // Le défaut constaté : 100 000 points, un seul corps de ~10 Mo, un
        // hub déjà déployé qui refuse au-delà de 2 Mio — pour toujours.
        let writer = FakeWriter::too_large_above(2 * 1024 * 1024);
        let mut buf = ExportBuffer::new();
        for i in 0..MAX_POINTS as u64 {
            let (line, ts) = ligne_reelle(i);
            buf.push_at(line, ts);
        }
        let mut backoff = Backoff::new();

        // Une tentative par seconde, comme la boucle d'envoi.
        let mut t = std::time::Instant::now();
        let mut ticks = 0;
        while !buf.is_empty() && ticks < 600 {
            flush_once(&writer, &mut buf, &mut backoff, t).await;
            t += Duration::from_secs(1);
            ticks += 1;
        }

        assert!(buf.is_empty(), "{} points restent après {ticks} s", buf.len());
        assert!(ticks <= 30, "{ticks} s pour vider le tampon");
        let bodies = writer.bodies();
        assert!(bodies.iter().all(|b| b.len() <= MAX_BATCH_BYTES));
        assert_eq!(bodies.iter().map(|b| b.lines().count()).sum::<usize>(), MAX_POINTS);
        assert_eq!(bodies[0].lines().next().unwrap(), ligne_reelle(0).0, "les plus anciens d'abord");
    }

    #[test]
    fn aucun_repli_avant_le_premier_echec() {
        let b = Backoff::new();
        assert_eq!(b.delay(), Duration::ZERO);
        assert!(b.ready_at(std::time::Instant::now()));
    }

    #[test]
    fn le_repli_double_a_chaque_echec() {
        let mut b = Backoff::new();
        let t0 = std::time::Instant::now();
        assert_eq!(b.record_failure_at(t0), Duration::from_secs(1));
        assert_eq!(b.record_failure_at(t0), Duration::from_secs(2));
        assert_eq!(b.record_failure_at(t0), Duration::from_secs(4));
        assert_eq!(b.record_failure_at(t0), Duration::from_secs(8));
    }

    #[test]
    fn le_repli_plafonne_a_soixante_secondes() {
        let mut b = Backoff::new();
        let t0 = std::time::Instant::now();
        for _ in 0..20 {
            b.record_failure_at(t0);
        }
        assert_eq!(b.delay(), Duration::from_secs(60));
    }

    #[test]
    fn le_repli_bloque_les_tentatives_avant_l_echeance() {
        let mut b = Backoff::new();
        let t0 = std::time::Instant::now();
        b.record_failure_at(t0);
        assert!(!b.ready_at(t0 + Duration::from_millis(999)));
        assert!(b.ready_at(t0 + Duration::from_secs(1)));
    }

    #[test]
    fn un_succes_remet_le_repli_a_zero() {
        let mut b = Backoff::new();
        let t0 = std::time::Instant::now();
        b.record_failure_at(t0);
        b.record_failure_at(t0);
        b.reset();
        assert_eq!(b.delay(), Duration::ZERO);
        assert!(b.ready_at(t0));
        // Le repli qui suit repart de la base, pas de là où il s'était arrêté.
        assert_eq!(b.record_failure_at(t0), Duration::from_secs(1));
    }
}
