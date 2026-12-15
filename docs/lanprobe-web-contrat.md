# LanProbe Web — contrat d'interface

Document de référence partagé entre le **hub** (`crates/lanprobe-web`, auto-hébergé
en conteneur) et la **sonde** (`crates/lanprobe-server` + client desktop Tauri).

Toute divergence entre les deux implémentations se règle ici, pas dans le code.

---

## 1. Vue d'ensemble

```
┌────────────────┐  1. enrôlement (code court, ou compte)  ┌──────────────────┐
│  sonde         │ ─────────────────────────────────────▶  │  lanprobe-web    │
│  (desktop ou   │ ◀──────────────────  jeton de sonde ──   │  (conteneur)     │
│   headless)    │                                          │                  │
│                │   2. battement de cœur (jeton sonde)     │  SQLite : users, │
│                │ ─────────────────────────────────────▶  │  probes, sites,  │
│                │                                          │  audit, settings │
│                │   3. mesures — RELAYÉES par le hub       │        │         │
│                │ ─────────────────────────────────────▶  │        ▼         │
└────────────────┘   line protocol, une seule adresse       │  InfluxDB 2      │
                                                             │  (embarqué,      │
                                                             │  local au hub)   │
                                                             └──────────────────┘
```

**Le hub relaie, il ne fait plus passer les sondes en écriture directe.** Une
sonde poste ses lots sur `POST /api/probes/{id}/write`, avec le même jeton que
son battement de cœur, et le hub les rejoue vers son Influx embarqué. Une
seule porte, une seule authentification, un seul certificat côté sonde —
Influx n'a plus besoin d'être joignable depuis le réseau de chaque site, ni
d'exposer un port dédié : seul le hub lui parle, en local.

Le hub ne bufferise pas ce qu'il relaie : accumuler ferait gonfler sa mémoire
sur une pointe d'écriture, et un redémarrage perdrait des mesures que la sonde
croit déjà livrées. Une panne d'Influx répond `502`, pas `500` — c'est le
signal pour la sonde de conserver son lot et de réessayer, là où un `4xx` lui
dirait de l'abandonner.

**Taille d'un lot : 32 Mio acceptés par le hub, 512 Kio envoyés par la sonde.**
La route `/write` accepte un corps jusqu'à `MAX_WRITE_BYTES` = 32 Mio — elle
seule, les autres gardent les 2 Mio d'axum. C'est ce qu'il faut pour qu'une
sonde jusqu'à la 2.4.11, qui envoie **tout** son tampon d'un coup (100 000
points, ~10 Mo, 20 Mo au pire réaliste), finisse par le vider : à 2 Mio elle
recevait un `413` chaque minute, pour toujours. Un `413` au-delà de la limite
est journalisé avec l'identifiant de la sonde et la taille annoncée. Les
sondes à jour, elles, découpent leur tampon (§5) et n'approchent jamais cette
limite.

Ce que le hub fait d'un gros corps, et les réponses qui en découlent :

| Étape | Règle | Réponse si elle échoue |
|---|---|---|
| Jeton | contrôlé **avant** de lire le corps : un inconnu ne fait rien lire | `401` |
| File | un corps de plus de 2 Mio (ou sans longueur annoncée) attend l'une des **deux** places « gros corps », 30 s au plus ; un corps plus petit — le cas normal — ne fait **jamais** la queue | `503`, la sonde réessaie |
| Lecture | le corps entier doit arriver en **60 s** ; sinon la place est rendue | `408` |
| Relais | vers Influx par morceaux d'1 Mio (Influx refuse au-delà de 25 Mo) | `502` |

Mémoire mesurée : ~75 Mio pour un corps de 32 Mio, ~212 Mio pour vingt envois
simultanés, que la file plafonne.

⚠️ **Un `502` peut survenir après une écriture partielle** : les morceaux
relayés avant la panne sont déjà dans Influx. La sonde rejoue alors le lot
entier, et c'est sans conséquence : le rejeu est **idempotent**, Influx
écrasant un point de mêmes mesure, étiquettes et horodatage.

**Pourquoi le battement de cœur reste un flux à part.** Les mesures ne disent
rien d'une sonde éteinte : « rien » ressemble exactement à « tout va bien »
dans une base de séries temporelles. Le battement de cœur est ce qui distingue
une sonde silencieuse d'une sonde absente. Sans lui, l'interface afficherait un
parc vert pendant qu'une sonde est débranchée depuis trois jours.

## 2. Sites et identité d'une sonde

### Sites

Les sondes sont groupées par **site**, sur le modèle Ubiquiti : un seul niveau de
regroupement, pas de hiérarchie client → site.

En pratique le site correspond au client, et les sondes portent les lieux : un
site « Durand » contenant les sondes « Paris », « Lyon », « Entrepôt ». Rien ne
l'impose — le nom du site est libre — mais c'est la lecture qui marche quand on
gère plusieurs clients depuis un seul hub.

**Un seul bucket InfluxDB pour tous les sites**, le site étant un *tag* sur les
points. Un bucket Influx porte avant tout une politique de rétention — ce n'est
pas une frontière de sécurité exploitable ici, puisque les jetons de sonde sont
en **écriture seule** et que le jeton de lecture ne quitte jamais le hub. Le
contrôle d'accès est fait par le hub, en SQL, pas par le découpage Influx.

Découper en un bucket par site imposerait un `union()` sur N buckets dès qu'on
veut une vue « tous les sites », et rendrait les variables Grafana pénibles. La
seule raison légitime d'y revenir serait une **rétention différente par site** —
on ajouterait alors un bucket dédié à ce site sans rien casser. L'inverse
(partir en buckets et vouloir revenir) serait une migration de données.

### Identité d'une sonde

| Champ | Rôle | Modifiable |
|---|---|---|
| `probe_id` | identité technique, UUIDv4, généré par le hub | non |
| `name` | étiquette lisible, saisie par l'utilisateur | oui |
| `site_id` | site d'appartenance | oui (déplacement) |
| `token` | authentifie la sonde auprès du hub | rotation possible |

Le `name` est **une étiquette, pas une identité**. Le renommer ne casse pas
l'historique : les points Influx sont tagués `probe_id`, et le hub résout le nom
à l'affichage. Un parc où l'on ne peut pas renommer une sonde sans perdre ses
courbes est un parc que personne ne renomme.

Le nom d'une sonde est unique **au sein d'un site**, pas globalement : deux sites
ont chacun le droit d'avoir leur « Baie RDC ».

### Tags écrits sur les points

| Tag | Stabilité | À quoi il sert |
|---|---|---|
| `probe_id` | stable | clé de jointure — ne change jamais |
| `site_id` | stable | filtrage par site, résiste au renommage |
| `probe` | change au renommage | lisibilité directe dans Grafana |
| `site` | change au renommage | lisibilité directe dans Grafana |
| `host` | — | conservé pour les tableaux de bord existants |

On écrit **à la fois l'identifiant et le nom**, en connaissance de cause : un
renommage crée une nouvelle série pour les tags lisibles, et les points antérieurs
gardent l'ancien nom. Le coût en cardinalité est négligeable (quelques renommages
sur la vie d'un parc) et le bénéfice est réel : les jointures restent stables sur
les identifiants, et quelqu'un qui branche Grafana directement sur le bucket lit
des noms plutôt que des UUID. Interroger toujours sur `probe_id` / `site_id`
quand on veut l'historique complet d'une sonde.

## 3. Endpoints du hub

Toutes les réponses d'erreur : `{ "error": "<message lisible>" }` avec le code HTTP adéquat.

### `GET /api/status` — public
```json
{ "needs_setup": true, "version": "1.2.0", "restart_required": false }
```
Seule route accessible sans authentification quand `needs_setup` est vrai.

⚠️ **`restart_required` dit que le hub sert encore l'état d'AVANT.** C'est un
drapeau du **processus** : rien ne le baisse, c'est le redémarrage qu'il réclame
qui le fait disparaître. Deux causes, vérifiées toutes les deux :

- **après une restauration de sauvegarde** — le processus tient encore l'ancienne
  base **ouverte** et continue de la servir. Sans ce drapeau, le hub refuse
  d'écrire (« readonly database ») et rien à l'écran ne l'explique : on conclut
  que la restauration n'a rien fait, et on la rejoue ;
- **après un changement de `tls_enabled`** — le mode de service (clair ou TLS) est
  lu au **démarrage**. Sans ce drapeau, on enregistre, on recharge en `https://`,
  on tombe sur rien, et on croit avoir cassé son hub.

Il est porté par `/api/status` pour que l'avertissement **survive au rechargement
de la page** : un message affiché une fois après l'action disparaîtrait au premier
rafraîchissement, alors que la condition, elle, dure jusqu'au redémarrage.

### `POST /api/setup` — création de l'admin initial
```json
{ "setup_token": "...", "username": "admin", "password": "..." }
```
Le `setup_token` est généré au démarrage tant qu'aucun compte n'existe, écrit en
`0600` dans le volume et affiché dans les logs du conteneur (`docker logs`).
Non rejouable : consommé au premier succès.

### `POST /api/login` → cookie de session `HttpOnly`

`429 { "error": "…", "retry_after": <s> }` (+ `Retry-After`) au-delà de 10
échecs en 5 min depuis une adresse, ou de 10 échecs en 15 min sur un compte —
voir § 27. Un compte inconnu paie un argon2 factice : le temps de réponse ne
dit pas si le compte existe.

### `POST /api/logout`

### `GET /api/sites` — authentification : session **ou** identifiants du compte
La sonde l'appelle avant l'enrôlement pour proposer une liste déroulante plutôt
qu'un champ libre — c'est ce qui évite qu'un « Durnad » se glisse dans le parc.
```json
[{ "site_id": "…", "name": "Durand", "probe_count": 3 }]
```
🔴 **`Basic` est refusé (`401`) à un compte qui a un second facteur** (TOTP ou
clé d'accès) : il vérifiait le mot de passe seul, un oracle qui ignorait le
TOTP. Même limitation de débit que `/api/login`.

### `POST /api/sites` — `{ "name": "Durand" }` → `201`. `409` si le nom existe déjà.
### `PATCH /api/sites/{id}` — les réglages du site : `{ "name": "…", "report_locale": "fr" | "en" | "es" | null }`
Renommage : les mesures passées gardent l'ancien tag `site` mais restent jointes par `site_id`.
⚠️ **`report_locale` a trois états.** Champ **absent** = on n'y touche pas — un
renommage seul n'efface pas la langue d'un client. `null` = retour au défaut du
hub. Une valeur hors des trois langues rend `400`, **avant** le renommage : un
refus ne laisse pas un site à moitié modifié. Le changement écrit une ligne
d'audit `site.report_locale` — il change ce qu'un client reçoit.

### `POST /api/me/lang` — `{ "lang": "fr" | "en" | "es" | null }`, rôle `viewer`
La langue de l'**interface**, par compte, rendue par `GET /api/me` dans `lang`.
`null` retire le réglage. Ouvert au rôle le plus bas : c'est une préférence
personnelle, comme le mot de passe de son propre compte.

### `POST /api/enroll-codes` — authentification : session
Génère un **code d'enrôlement court** (8 caractères, valable 15 minutes, à usage
unique), affiché dans l'interface avec l'URL du hub :

```json
{ "code": "K7M2-4PQX", "site": "Durand", "expires_at": 1756340100 }
```

C'est le chemin **recommandé** pour enrôler une sonde : l'utilisateur colle une
URL et un code, rien d'autre. Taper l'identifiant et le mot de passe du compte
admin sur chaque machine sonde est à la fois pénible et une mauvaise idée — un
poste compromis ne doit pas livrer les identifiants de l'interface. Un code
expiré ou déjà consommé n'ouvre rien.

### `POST /api/probes/enroll` — code d'enrôlement **ou** identifiants du compte
```json
{ "code": "K7M2-4PQX", "name": "Paris" }
```
ou, pour un usage scripté :
```json
{ "username": "admin", "password": "...", "name": "Paris", "site": "Durand" }
```
Avec un code, le site vient du code ; il n'est pas à ressaisir.
`site` est résolu par nom, insensible à la casse. S'il n'existe pas, le hub le
crée (compte « tous les sites » seulement, voir § 17) et le signale par `site_created: true` — le champ existe pour que l'app
affiche « nouveau site créé », faute de quoi une faute de frappe passerait
inaperçue jusqu'à ce qu'on cherche une sonde dans le mauvais parc.

→ `201`
```json
{
  "probe_id": "0c1e…",
  "name": "Paris",
  "site_id": "…",
  "site": "Durand",
  "site_created": false,
  "token": "…",
  "influx": {
    "url": "https://lanprobe-web.example.org:8086",
    "org": "lanprobe",
    "bucket": "lanprobe",
    "token": "…"
  },
  "heartbeat_interval_secs": 60
}
```

Le jeton Influx renvoyé est **restreint en écriture au seul bucket**. Une sonde
compromise ne peut ni lire les mesures des autres, ni les effacer.

Si `name` est déjà pris **dans ce site**, le hub répond `409` — deux sondes
« Paris » chez Durand rendent l'interface inutilisable, autant le refuser tout de
suite. Le même nom dans un autre site est parfaitement légitime.

### `POST /api/probes/{id}/heartbeat` — authentification : `Authorization: Bearer <token sonde>`
```json
{
  "version": "1.2.0",
  "platform": "linux",
  "buffered_points": 0,
  "last_write_ok": true
}
```
→ `200`
```json
{ "ok": true, "name": "Paris", "site_id": "…", "site": "Durand",
  "heartbeat_interval_secs": 60 }
```
Et, quand une rotation de clé est en attente, la nouvelle clé d'écriture :
`"influx": { …, "token_version": 3 }` (voir section 9).

C'est la réponse au battement de cœur qui propage aux sondes tout changement
décidé côté hub — renommage, changement de cadence, nouvelle clé. Une sonde
n'interroge jamais le hub pour savoir si quelque chose a bougé.

`buffered_points` remonte la profondeur du tampon local : une sonde qui accumule
sans écrire est visible dans l'interface **avant** qu'on découvre le trou dans les
graphes.

### `GET /api/probes[?site=<site_id>]` — authentification : session
```json
[{
  "probe_id": "0c1e…", "name": "Paris",
  "site_id": "…", "site": "Durand", "platform": "linux",
  "version": "1.2.0", "last_seen": 1756339200, "status": "online",
  "buffered_points": 0, "created_at": 1756332000
}]
```

`status` est **dérivé**, jamais stocké :
- `online` — dernier battement < 3 × `heartbeat_interval_secs`
- `stale` — < 2 h
- `offline` — au-delà

⚠️ **Deux heures, pas vingt-quatre.** Le seuil ne décrit pas une panne, il
décide quand quelqu'un doit se déplacer. Un redémarrage ou une mise à jour
dépassent rarement vingt minutes ; une sonde muette depuis deux heures est un
problème qu'on veut régler **dans la journée**, pas retrouver le lendemain
matin. À vingt-quatre heures, l'état « hors ligne » arrivait toujours trop
tard pour servir à quelque chose.

Stocker un statut obligerait quelqu'un à le mettre à jour ; une valeur dérivée ne
peut pas mentir sur sa propre fraîcheur.

### `PATCH /api/probes/{id}` — `{ "name": "Nouveau nom", "site_id": "…" }`
Les deux champs sont facultatifs. Changer `site_id` déplace la sonde d'un site à
l'autre ; son historique la suit, puisqu'il est joint sur `probe_id`.
### `DELETE /api/probes/{id}` — révoque le jeton. **Ne supprime aucune mesure.**
### `GET /api/probes/{id}/metrics` — requête Flux proxifiée

Le navigateur ne parle jamais directement à Influx : le jeton de lecture reste
côté serveur.

| Paramètre | Défaut | Rôle |
|---|---|---|
| `measurement` | — | filtre sur `_measurement`. Absent ou vide : tout ce que la sonde écrit. `[A-Za-z0-9_]+` seulement, sinon `400`. |
| `range` | `-24h` | fenêtre glissante (`-30m`, `-7d`, `-4w`…) |
| `start`, `stop` | — | bornes explicites, **en secondes epoch** |
| `max_points` | `800` | points affichables — en pratique la largeur du graphe en pixels |

🔴 **`measurement` passe une liste blanche, puis `flux_string`, qui échappe aussi
`$`** (audit RSSI du 16/11, F2). `${…}` est l'interpolation de chaîne de Flux :
une valeur de l'URL devenait une expression évaluée avec le jeton opérateur.
Et **un refus d'Influx ne remonte plus tel quel** sur `/metrics`, `/uptime`,
`/sla`, `/sla.csv` ni dans la cause d'un rapport : `502` avec le détail pour un
`admin`, une phrase sans contenu pour les autres — le détail part au journal du
conteneur.

**`start`/`stop` priment sur `range`**, et seulement s'ils tiennent debout : les
deux présents, et `stop > start`. Des bornes incomplètes ou inversées retombent
sur la fenêtre glissante — une fenêtre vide rendrait un rapport à 0 %, qu'on lit
comme une panne totale plutôt que comme une saisie fautive.

⚠️ Ces deux bornes ont été **déclarées puis ignorées en silence** : demander « du
20 au 22 » rendait la dernière heure, sous une légende qui annonçait trois jours,
et l'interface compensait en sur-tirant tout depuis le début de la plage pour
découper elle-même. Un paramètre accepté et ignoré est pire qu'un paramètre
refusé. La même fenêtre sert désormais à la clause Flux, au tableau par adresse
publique et au calcul du pas d'agrégation : un seul endroit décide de la période,
deux calculs séparés finiraient par légender une courbe avec la période d'une
autre.

⚠️ **Une fenêtre glissante illisible rend `400 { "error": "fenêtre illisible" }`,
jamais un repli muet.** `range=nawak` ou `range=12x` retombaient en silence sur une
heure : l'écran affichait une heure sous une légende qui annonçait autre chose, et
rien ne permettait de s'en apercevoir. Un refus se comprend, un repli muet non.

⚠️ **Le signe est normalisé : `24h` et `-24h` désignent tous les deux le passé.**
En Flux une durée **positive** part de maintenant vers l'**avant** — `range(start:
24h)` visait les 24 h à venir, Influx refusait, et le hub rendait **502**, donc
« InfluxDB est en panne » pour une saisie parfaitement anodine. Même faute
d'honnêteté que le `500` sur une sonde inconnue : elle envoie chercher une panne
qui n'existe pas. Unités acceptées : `s`, `m`, `h`, `d`, `w`, et rien d'autre —
l'alphabet est clos par construction, jamais un fragment de Flux ne sort d'ici.

**Les cinq routes de fenêtre se comportent pareil** — `/metrics`, `/sla`,
`/sla.csv`, `/uptime` et `/public-ips` : mêmes paramètres, même refus, même
période. Il n'y a pas d'exception à retenir.

🔴 **Et ce n'est plus une règle à appliquer route par route : la chaîne n'est plus
lue qu'UNE fois.** Deux lectures cohabitaient — l'une pour écrire la clause Flux,
l'autre pour obtenir des secondes — et elles ne comprenaient pas la même chose. Le
refus et la durée pouvaient donc se contredire, et l'ont fait **trois** fois :

1. `24h` visait le **futur** dans la clause Flux (`502`) et le passé en secondes ;
2. `nawak` était refusé d'un côté et valait 24 h de l'autre — d'où le repli muet
   resté sur `/public-ips` quand les autres routes avaient été corrigées ;
3. une valeur numérique **énorme** (`99999999999999999999h`) partait en `502` par
   un chemin et retombait sur 24 h par l'autre.

Une seule lecture, une seule décision : la clause Flux, le libellé rendu et les
bornes en secondes viennent maintenant du même objet, construit une fois par
requête. C'est ce qui ferme la porte, là où corriger chaque route la laissait
ouverte pour la suivante.

```json
{ "range": "-24h",
  "aggregated_every": "15m",
  "series": [ { "field": "latency_ms · 1.1.1.1", "measure": "latency_ms",
                "tags": { "ip": "1.1.1.1" },
                "points": [ { "t": 1756339200000, "v": 12.4 } ] } ] }
```

`range` reprend la fenêtre demandée, sous la forme `"<start>..<stop>"` quand elle
est explicite. `field` est le **libellé** — le champ décoré de ses étiquettes — et
`measure` le nom **nu** du champ : c'est `measure` qu'on compare, jamais le
libellé. Chercher `latency_ms` dans `latency_ms · 10.0.30.12` est l'un des trois
défauts du 29/08 (voir « Ce qui est testé »). Les étiquettes qui ne distinguent
rien ici (`probe_id`, `site_id`, `probe`, `site`, `host` — la requête porte déjà
sur une seule sonde) sont retirées : gardées, elles décoreraient identiquement
toutes les courbes.

#### Quand le hub agrège — et quand il ne le fait pas

⚠️ **On agrège parce que les points ne tiennent pas dans le graphe, jamais parce
que la plage est longue ou parce qu'elle est ancienne.** Dix minutes prises il y
a trois mois se rendent **brutes**, sans le moindre `aggregateWindow` : les points
existent, ils tiennent dans la carte, il n'y a aucune raison de les moyenner.
Quatre-vingts jours à un ping par seconde font sept millions et demi de points par
cible, que le navigateur n'affichera jamais.

La règle tient en une comparaison : **durée de la fenêtre en secondes ≤
`max_points` → points bruts**. Sinon le pas est le quotient, arrondi à l'échelon
**lisible** supérieur (`1s`, `2s`, `5s`, `10s`, `15s`, `30s`, `1m`… jusqu'à `24h`
et `7d`). Une fenêtre plus large que le dernier échelon retombe sur lui, jamais
sur « brut ».

La durée est un **majorant du nombre de points**, pas un compte : à une mesure
par seconde, une fenêtre de *n* secondes en porte au plus *n*. Le hub ne sait pas
combien de points existent sans les lire, et sur-agréger un peu vaut mieux que de
découvrir le débordement une fois la réponse partie. Arrondir vers le haut
garantit en prime de ne jamais dépasser la largeur demandée — et « moyenné par
30 min » se lit là où « moyenné par 1 847 s » ne se lit pas.

`max_points` est **borné à 100..5000** : la valeur vient du **navigateur**, `0`
diviserait par zéro et `10 000 000` rendrait la protection inopérante.

⚠️ **`aggregated_every` est ABSENT de la réponse quand elle est brute** — jamais
`null`, jamais `"1s"`. C'est ce qui permet à l'interface de n'annoncer une moyenne
que s'il y en a une : légender des mesures prises à la seconde par « moyenné par
1 s » serait une affirmation fausse, du même genre que celle qu'on corrige ici.

#### ⚠️ Ce qu'on agrège dépend de ce qu'on mesure

Quand le hub agrège, il ne traite pas toutes les séries de la même façon — et
l'asymétrie est voulue. C'est exactement le genre de chose qu'un relecteur pressé
« corrige » par cohérence apparente.

| Type de série | Agrégation | Champs rendus |
|---|---|---|
| latence, débits… (valeurs continues) | `mean` **et** `max` | `latency_ms` (la moyenne) et `latency_ms_max` |
| disponibilité — `alive`, `icmp_ok`, `dns_ok`… (booléens) | `mean` **seule** | `alive`, qui **est** le taux |
| texte — `state`, `server`, `result_url` | aucune, rendu brut | le champ, tel quel |

Le nom **nu** reste à la moyenne, pour que l'interface qui cherchait `latency_ms`
continue de le trouver ; seul l'extrême prend un suffixe.

⚠️ **Sur une valeur continue, c'est le maximum qui préserve l'incident.** Une
moyenne sur deux heures noie un pic à 800 ms dans une valeur à 12 ms : la courbe
reste crédible et l'incident disparaît. Une valeur plausible et fausse est pire
qu'une valeur absente.

🔴 **Sur une disponibilité, ni minimum ni maximum : un TAUX.** `max(alive)` vaut 1
dès qu'**un seul** ping passe — cinquante minutes de coupure sur une heure
s'afficheraient « tout va bien ». Mais `min(alive)` vaut 0 dès qu'un seul ping
échoue, et un plancher entre 0 et 1 ne se lit pas davantage. La bonne réponse n'est
aucun des deux : « 95 % sur la période » se lit d'un coup, et c'est exactement ce
que `mean` sur un booléen converti en 0/1 calcule. Le support visuel d'une coupure
reste la bande verte et rouge, pas un extrême.

⚠️ **Il n'existe donc aucun champ `alive_min` ni `alive_max`.** `alive_min` a
existé quelques heures le 02/09 avant d'être retiré (`64612dd`) : ne pas le
réintroduire au nom de la symétrie avec `latency_ms_max`. La règle commune n'est
pas « un extrême partout », c'est « la valeur qui ne ment pas sur la période ».

Le tri se fait sur le **type Influx**, donc avant `toFloat()` : après conversion,
un booléen ne se distingue plus d'un compteur qui vaut 0 ou 1.

⚠️ Les champs **texte** (`state` d'`internet_status`, `server` d'un speedtest) ne
se moyennent pas et sont rendus **bruts**, dans leur propre `yield` : `mean` sur
une chaîne fait échouer la requête **entière**, donc les trois graphes de la fiche
d'un coup.

⚠️ **`createEmpty: false`, sans exception.** Un intervalle où rien n'a été mesuré
ne produit **aucun point** — ni zéro, ni valeur interpolée. Un trou reste un trou.
Même règle que le `confirmed_until` du §15 : on ne déduit jamais un fait d'un
silence. Un zéro inventé se lirait comme une latence nulle sur une courbe et comme
une coupure sur une autre ; les deux sont faux, et aucun des deux ne se voit.

### `GET /api/probes/{id}/sla` — les relevés bruts d'un rapport

Même construction de fenêtre que les métriques : `range`, ou `start`/`stop` qui
priment (voir ci-dessus). ⚠️ `max_points` n'a **aucun effet** ici : rien n'est
agrégé, jamais.

```json
{ "probe": "Paris", "site": "Durand", "range": "-24h",
  "start": null, "stop": null, "generated_at": 1756418401,
  "targets": [ { "ip": "10.0.8.1",
                 "samples": [ { "timestamp": 1756332001, "alive": true,
                                "latency_ms": 3.1 },
                              { "timestamp": 1756332002, "alive": null,
                                "latency_ms": 4.0 } ],
                 "coverage": { "window_secs": 86401, "covered_secs": 75600,
                               "gap_secs": 10801 } } ],
  "internet": [ … ], "speedtests": [ … ],
  "discovery": { … } | null, "ports": { … } | null,
  "public_ip_history": [ … ] }
```

`start` et `stop` sont **renvoyés tels qu'ils ont été demandés** — `null` sur une
fenêtre glissante. `timestamp` est en **secondes**, pas en millisecondes comme les
points des métriques : c'est l'unité des relevés de l'application, et le rapport
doit pouvoir mélanger les deux origines.

⚠️ **Rendus bruts, jamais agrégés**, et c'est délibéré : le rapport ne se contente
pas de moyennes, il liste les coupures avec leur durée. Un résumé calculé par le
hub l'obligerait à refaire ce que l'application sait déjà faire, et les deux
finiraient par diverger sur la définition d'une coupure.

⚠️ **Ce que ce rapport ne prétend pas savoir.** Il ne rend que ce qui a été
**mesuré** : une période sans relevé n'y produit aucun échantillon, et n'est donc
ni « en panne » ni « disponible » — elle est **indéterminée**. Les pourcentages
calculés par-dessus ne totalisent volontairement pas 100 % ; le reste est la part
assumée d'inconnu (§15). Une coupure imputée à la mauvaise période, ou une période
muette comptée comme disponible, a l'air normale et personne ne la remet en cause :
c'est le mode de panne que ce projet refuse partout ailleurs.

L'historique des adresses voyage **avec** le rapport plutôt qu'à côté : le tableau
de l'écran et l'onglet du classeur découpent alors les mêmes relevés avec les mêmes
intervalles. Deux sources séparées finiraient par diverger d'une minute et
donneraient deux disponibilités différentes pour la même période.

Le volet `internet` est le seul qui **dégrade** : si sa requête échoue, le rapport
part sans lui plutôt que d'échouer en entier — l'absence se voit à l'écran.

#### 🔴 « Disponible » : une seule définition, et elle exclut le silence

C'est **le** mot qu'il ne faut pas laisser diverger : trois calculs — les
échantillons de `/sla`, les taux de `/sla.csv`, la route `/uptime` — et un seul
sens. Le contrat est l'endroit qui doit l'empêcher, parce qu'une seconde
définition ne se voit jamais : les deux rendent un pourcentage crédible.

**Un relevé est disponible quand son champ `alive` vaut vrai, indisponible quand
il vaut faux, et INDÉTERMINÉ quand la sonde ne l'a pas écrit.** `alive` est donc
un booléen **ou `null`**, jamais un booléen seul.

⚠️ **Ce qui n'a pas été mesuré sort du dénominateur** : il ne le gonfle pas et ne
le déflate pas. Un indéterminé n'est ni un succès ni un échec — le compter comme
un échec donnerait 50 % là où la seule mesure existante dit 100 %.

⚠️ **Il n'y a plus de repli sur « une latence existe ».** Ce repli faisait d'une
latence écrite un verdict de disponibilité : toutes les mesures antérieures au
champ `alive` ressortaient à **100 %**, un chiffre que personne n'avait, dans un
document remis au client. C'est le silence transformé en fait, la faute que ce
dépôt refuse partout ailleurs.

⚠️ **Les latences, elles, restent comptées même sur un relevé indéterminé.** Une
latence écrite **est** une mesure vraie : l'écarter perdrait de l'information
réelle à cause d'un verdict manquant. Moyenne, minimum, maximum et p95 portent
donc sur tous les relevés qui ont une latence, pas seulement sur les déterminés.

🔴 **Sans un seul relevé déterminé, il n'y a pas de pourcentage** : le taux vaut
`null`, jamais `0`. Rendre `0` affirmerait une panne **totale** — pire encore que
le faux 100 % qu'on corrigeait, et sur le même document. Le type l'interdit
(`Option<f64>` côté Rust, `number | null` côté navigateur) plutôt qu'un drapeau à
côté : un drapeau finit toujours par ne pas être lu.

Le nombre de relevés **indéterminés** est compté et rendu, jamais tu : « 100 % sur
trois relevés » et « 100 % sur trois relevés et neuf mille indéterminés » ne se
lisent pas pareil.

⚠️ Côté navigateur, la même règle impose `alive === false` là où on écrirait
spontanément `!alive` : la négation est vraie pour `null`, et le détecteur de
coupures **ouvrait une coupure inventée à chaque indéterminé** — le faux rouge que
la règle cherche précisément à éviter, réintroduit par une commodité d'écriture.

Une cible qui n'a **aucun** relevé sur la fenêtre n'apparaît pas dans le rapport :
elle n'y figure pas à 0 %.

#### La couverture : ce que la fenêtre a réellement mesuré

Un taux ne dit rien de sa propre assise. « 100 % » sur trois relevés d'une fenêtre
de trois mois est vrai et trompeur à la fois. Chaque cible porte donc sa
**couverture**, calculée par le hub et transportée avec le rapport :

```json
"coverage": { "window_secs": 86401, "covered_secs": 75600, "gap_secs": 10801 }
```

🔴 **Le seuil au-delà duquel un espacement devient un trou est l'intervalle
MÉDIAN observé, multiplié par trois — jamais une cadence supposée.** À 60 s de
cadence, 70 s d'écart est normal ; à 1 s, c'est un trou. Écrire « au-delà de 3 s »
supposerait la seconde et redeviendrait faux, en silence, le jour où la cadence
sera réglable. Seules les données tranchent. Le facteur 3 est celui du parc : deux
relevés manqués arrivent, trois d'affilée décrivent autre chose.

⚠️ **Les bords de la fenêtre comptent.** Entre le début de la fenêtre et la
première mesure, puis entre la dernière et la fin, ce sont aussi des trous — et
comptés **en entier**, puisqu'aucun relevé ne les ouvre. Les oublier ferait passer
une sonde enrôlée hier pour couvrant « 100 % » d'une fenêtre de 87 jours : le faux
le plus gros possible, et le plus facile à laisser passer. Un trou intérieur, lui,
ne compte que son **excédent** : le pas normal est déjà couvert par le relevé qui
l'ouvre.

⚠️ **Moins de deux relevés ne donne aucun intervalle, donc aucune médiane** : la
fenêtre est alors intégralement un trou. On n'attribue aucune durée à un point
isolé — ce serait inventer la cadence que ce calcul refuse justement de supposer.

⚠️ **Rien n'est affiché quand la couverture est complète.** C'est une information
de **complétude, pas une alerte** : les trous d'aujourd'hui viennent surtout d'une
période antérieure à la fonctionnalité et doivent tendre vers zéro. Une mention
permanente serait du bruit qui finit par masquer le cas où elle compte. Et une
fenêtre **vide** n'est pas complète : sans cette garde, `gap_secs == 0` la
déclarait « tout va bien » sur une période qui n'existe pas.

La couverture est calculée **une seule fois, dans le hub**, et transportée — jamais
recalculée dans le navigateur. Le classeur remis au client et l'export CSV doivent
annoncer la même complétude ; deux calculs finiraient par diverger d'un point, et
c'est celui du document qu'on ne saurait plus expliquer.

### `GET /api/probes/{id}/public-ips` — l'historique des adresses, même fenêtre

```json
{ "intervals": [ { "public_ip": "88.120.0.1", "interface": "en0",
                   "gateway": "10.6.8.1", "local_subnet": "10.6.8.0/24",
                   "confirmed_from": 1756332000, "confirmed_until": 1756418400,
                   "label": "Bureau" } ] }
```

Les intervalles qui **chevauchent** la fenêtre, du plus ancien au plus récent, et
**non rognés** : `confirmed_from` / `confirmed_until` restent les dates réelles de
confirmation (§15). Les couper aux bornes demandées confondrait « l'adresse a été
confirmée jusqu'ici » avec « ma fenêtre s'arrête ici » — c'est à l'affichage de
rogner, pas à la source.

⚠️ **Ce que cette route ne prétend pas savoir.** Le **trou** entre le
`confirmed_until` d'un intervalle et le `confirmed_from` du suivant **est** la zone
indéterminée, et rien ne le comble : ni prolongation jusqu'au suivant, ni
interpolation. Une fenêtre antérieure à la mise en place de l'historique ne
contient donc **aucun** intervalle et ressort entièrement en « indéterminé » —
c'est la vérité, pas une panne, et c'est à l'interface de le dire ainsi. Une sonde
sans historique rend un tableau vide : l'absence d'intervalle n'est pas une erreur.

⚠️ **Une sonde inexistante rend `404 { "error": "sonde inconnue" }`**, comme sur
les cinq autres routes de la fiche. Un tableau vide **affirmerait** que la sonde
existe et n'a jamais changé d'adresse : sur un identifiant mal saisi, c'est une
réponse plausible et fausse, et elle se lit exactement à l'envers de la vérité.
« Aucun intervalle » et « cette sonde n'existe pas » sont donc deux réponses
distinctes, et le cas légitime est intact : une sonde qui **existe** sans
historique rend toujours `200` avec un tableau vide.

🔴 **Une sonde hors portée rend le même code et le même message qu'une sonde
inexistante — et c'est une propriété, pas une négligence.** Distinguer les deux
apprendrait à un compte restreint que la sonde d'un autre client existe (§17),
c'est-à-dire exactement ce que la portée protège. Elle est tenue sous test
(`the_address_history_hides_an_out_of_scope_probe_behind_the_same_404`) parce
qu'un correctif bien intentionné qui « améliore les messages d'erreur » la casserait
sans y penser : le message le plus utile est ici celui qui en dit le moins.

Le libellé de réseau (« Maison », « Bureau ») est joint ici, résolu par le **site**
de la sonde : sous CGNAT deux clients partagent l'adresse publique, et souvent la
même `192.168.1.1` de box — la jointure par site évite qu'un libellé remonte dans
le rapport d'un autre.

### `GET /api/probes/{id}/sla.csv` — le même rapport, aplati

`text/csv; charset=utf-8`, en pièce jointe `sla-<sonde>-<fenêtre>.csv`. Treize
colonnes :

```
sonde,site,fenetre,cible,disponibilite_pct,latence_moy_ms,latence_min_ms,
latence_max_ms,latence_p95_ms,releves,echecs,indetermines,couverture
```

`disponibilite_pct` suit **la même** définition de « disponible » que `/sla` — voir
ci-dessus. `releves` est le nombre de relevés **déterminés**, c'est-à-dire le
dénominateur du pourcentage ; `indetermines` compte ceux qui n'ont pas de verdict,
et il est là pour qu'un « 100 % sur trois relevés » ne se lise pas comme un « 100 %
sur neuf mille ». Les colonnes de latence comptent tous les relevés qui portent une
latence, indéterminés compris.

⚠️ **Deux cellules ne sont JAMAIS numériques, et c'est structurel :**

| Cellule | Valeurs | |
|---|---|---|
| `disponibilite_pct` | `99.87` … ou le mot `indetermine` | ni vide, ni `0.00` |
| `couverture` | `complete`, `87.4 % mesures`, ou `indetermine` | jamais `87.4` seul |

Une cellule **vide** se lit comme un oubli de l'outil ; `0.00` se lit comme une
panne totale. Et surtout : **un tableur agrège ce qui est numérique**. Un `0` ou un
`87.4` posé là se retrouve dans une moyenne de colonne et fait renaître, dans le
document remis au client, le chiffre exact que le hub a refusé de calculer. Le mot
ferme cette porte de derrière — c'est sa fonction, pas sa présentation.

⚠️ **La couverture ne s'affiche pas quand elle est complète** : la cellule dit
`complete` plutôt qu'un « 100 % » qu'on finirait par moyenner lui aussi.

La route honore `start`/`stop` comme les autres (`2c59ca1`) : le libellé de la
fenêtre, le nom du fichier et la requête viennent tous du même calcul, de sorte que
la période lue et la période annoncée ne peuvent plus diverger. ⚠️ Elle lisait
`range` seul jusque-là : demander « du 1er au 31 » rendait les dernières 24 h dans
un fichier qui partait chez un client. **Le bon en-tête sur les mauvaises données
est le pire des deux mondes** — rien, dans le fichier, ne permet de s'en apercevoir.

⚠️ **Aucun écran ne l'appelle.** L'export de l'interface est un classeur construit
dans le navigateur à partir de `/sla`. Cette route est une URL à ouvrir à la main —
écrite, testée, sans appelant, exactement comme la route de retrait du §20 l'a été.
Ne pas supposer qu'elle est branchée quelque part.

### `GET /api/probes/{id}/uptime` — le taux par cible, agrégé côté Influx

Mêmes paramètres de fenêtre que `/metrics` et `/sla` ; `404` sur une sonde
inconnue, `400` sur une fenêtre illisible.

```json
{ "range": "-24h",
  "targets": [ { "ip": "10.0.8.1",  "uptime_pct": 99.87, "samples": 8640,
                 "first_at": 1788000000, "last_at": 1788086399,
                 "max_gap_secs": 20 },
               { "ip": "10.0.8.20", "uptime_pct": null,  "samples": 0,
                 "first_at": null, "last_at": null, "max_gap_secs": null } ] }
```

⚠️ **Ce n'est pas un doublon de `/sla`, c'est l'autre bout du même chiffre.**
`/sla` rend des relevés **bruts** et la fiche se rafraîchit toutes les trois
secondes : le rejouer pour afficher un pourcentage ferait relire des millions de
points par tour d'horloge. Ici Influx ne renvoie qu'**une ligne par cible**.

🔴 **Le même chiffre que `compute_sla`, et c'est tenu sous test.** `mean()` d'un
booléen converti en 0/1 **est** le taux, arithmétiquement identique au calcul brut.
Un test compare les deux chemins sur les mêmes données et casse si l'un dérive :
deux pourcentages différents sur le même écran seraient pires que pas de
pourcentage du tout.

Un relevé indéterminé sort du dénominateur **par construction** et non par
précaution : le filtre `_field == "alive"` ne sélectionne que les points qui
portent un verdict, donc `count()` ne les voit pas. `samples` est ce dénominateur.

`uptime_pct` vaut **`null`** — jamais `0` — dès qu'aucun relevé déterminé n'existe
sur la fenêtre. Même règle que partout : `0 %` se lirait comme une panne totale.

🔴 **`first_at`, `last_at`, `max_gap_secs` : de quoi dire, à côté du taux, quelle
part de la période n'a AUCUN relevé.** Un taux sans sa couverture est **plausible
et faux** : « 99,50 % » sur six heures dont vingt-huit minutes seulement ont été
mesurées se lit « tout va bien depuis six heures ». Le taux, lui, reste juste —
l'indéterminé sort du dénominateur, c'est la règle — mais l'écran ne disait nulle
part que la période n'avait pas été mesurée. Les deux bornes sont en **secondes
epoch** ; `max_gap_secs` est le plus grand écart entre deux relevés consécutifs.

⚠️ **Trois agrégats de plus, une ligne par cible chacun**, comme `mean()` et
`count()`. Le volume de la route ne change pas : elle ne relit toujours pas les
horodatages bruts que `/sla` seul peut se permettre de lire.

🔴 **`sort(columns: ["_time"])` fait partie du contrat, pas de la décoration.**
Vérifié sur un influxd 2.9.1 jetable, sur une cible portant **deux séries** (un
`host` qui change) : sans lui, `group` les **concatène** au lieu de les fusionner
dans l'ordre du temps, et les trois rendus mentent ensemble — `first` rend le
premier point de la seconde série, `last` le dernier de la première, `elapsed`
un écart de 2 s là où les relevés sont à la seconde. Un `first` trop tardif
gonfle le trou annoncé : le seul sens qui casse le minorant.

⚠️ `max_gap_secs` se lit dans la colonne **`elapsed`**, pas dans `_value` :
`elapsed()` ajoute sa colonne et laisse `_value` intact — celui du relevé, donc
le booléen `alive`. Le lire là rendrait 0 ou 1.

⚠️ `elapsed()` ne rend **aucune ligne** sous deux relevés : `max_gap_secs` vaut
alors `null`. Constaté sur un influxd réel, pas supposé.

🔴 **La couverture FINE ne figure toujours PAS ici, et pour la raison d'origine.**
Un chemin agrégé n'a pas les horodatages ; la déduire des intervalles vides
donnerait une résolution plus grossière que celle du rapport, donc deux chiffres
contradictoires sur la même donnée. Ce que ces trois valeurs permettent est
différent et volontairement **plus faible** : un **minorant** du trou, calculé sur
les deux BORDS et sur le PLUS GRAND trou intérieur — pas sur les autres.
`compute_coverage` (§ rapport) les additionne tous, son chiffre est donc toujours
supérieur ou égal. L'interface l'annonce en conséquence — « au moins X % de la
période sans relevé » — et les deux écrans ne peuvent pas se contredire.

⚠️ Le calcul du minorant vit dans `web-ui/src/lib/uptime.ts` (`unmeasuredLabel`),
avec ses tests. Il n'y suppose **aucune cadence**. Son seuil ne peut pas être
« 3 × l'intervalle moyen » : *moyenne ≥ médiane* est **faux** en général — sur les
intervalles `[1, 1, 1, 10, 10, 10, 10]` la médiane vaut 10 et la moyenne 6,1 — et
un tel seuil serait plus permissif que celui du rapport. C'est
`3 × 2 × moyenne` qui est employé, en s'appuyant sur la majoration
*médiane ≤ 2 × moyenne*, toujours vraie : au moins la moitié des intervalles sont
≥ la médiane, donc leur somme, majorée par la durée totale, donne
`durée ≥ (k/2) × médiane`. Un test tient le contre-exemple, un autre la propriété
sur sept formes de relevés. Quand la complétude exacte compte, c'est `/sla` qui la
porte.

### `GET /api/probes/{id}/inventory?kind=ports|discovery|speedtest`

Le détail des scans vient de **SQLite**, pas d'Influx (§12).

- `kind=ports` ou `discovery` → `{ "scan": … | null }`, le **dernier** scan connu.
  ⚠️ `null`, et non un scan vide : « jamais lancé » et « lancé, rien trouvé »
  appellent deux phrases différentes à l'écran.
- `kind=speedtest` → `{ "speedtests": [ … ] }`, les 50 derniers tests.
- `kind` absent ou inconnu → `400`. Une sonde inconnue → `404`.

### Les routes de l'app mobile — décrites ailleurs, listées ici

Elles ne sont pas dépliées dans cette section parce qu'elles portent chacune une
règle qui déborde de la forme de la réponse. Elles restent néanmoins des routes
du hub, et un lecteur qui parcourt le §3 doit savoir qu'elles existent.

| Route | Détaillée en |
|---|---|
| `POST /api/me/pair-codes`, `POST /api/pair`, `POST /api/devices/token` | §22 |
| `GET`/`PATCH /api/me/devices[/{id}]`, `POST /api/me/devices/{id}/{revoke,archive}` | §22 |
| `GET /api/devices[?user=][&archived=]`, `POST /api/devices/{id}/{revoke,archive}` | §22 |
| `POST`/`GET /api/sites/{id}/reports`, `GET /api/reports/{id}`, `GET /api/reports/{id}/file` | §23 |
| `GET /api/packages`, `POST /api/packages/{platform}/fetch`, `GET /api/packages/{platform}/file` | §24 |

⚠️ **`POST /api/pair` et `POST /api/devices/token` ne sont pas authentifiées par
session** — c'est le code, puis le secret d'appareil, qui authentifient. Elles
rejoignent donc `POST /api/probes/enroll` et les quatre routes à jeton de sonde
dans le groupe « ouvert », et **pas** le groupe `/api/me/*` : y ranger
`/api/devices/token` l'aurait mise derrière la garde de session, c'est-à-dire
derrière ce qu'elle existe pour remplacer.

## 4. Schéma SQLite

```sql
CREATE TABLE users (
  id            INTEGER PRIMARY KEY,
  username      TEXT NOT NULL UNIQUE,
  password_hash TEXT NOT NULL,          -- argon2id
  role          TEXT NOT NULL DEFAULT 'admin',
  created_at    INTEGER NOT NULL,
  ui_locale     TEXT,                   -- langue de l'INTERFACE. NULL = au navigateur de décider
  scope_all     INTEGER NOT NULL DEFAULT 0, -- v31 : 1 = tous les sites (§ 17). 0 = user_sites, et RIEN s'il est vide
  demo          INTEGER NOT NULL DEFAULT 0  -- v33 : compte de démonstration (§ 27). Jamais sur un admin
);

CREATE TABLE sites (
  site_id       TEXT PRIMARY KEY,       -- UUIDv4
  name          TEXT NOT NULL UNIQUE COLLATE NOCASE,
  created_at    INTEGER NOT NULL,
  report_locale TEXT                    -- langue des RAPPORTS de ce client. NULL = défaut du hub
);

CREATE TABLE probes (
  probe_id        TEXT PRIMARY KEY,
  site_id         TEXT NOT NULL REFERENCES sites(site_id),
  name            TEXT NOT NULL,
  token_hash      TEXT NOT NULL,        -- argon2id : jamais le jeton en clair
  platform        TEXT,
  version         TEXT,
  last_seen       INTEGER,
  buffered_points INTEGER DEFAULT 0,
  created_at      INTEGER NOT NULL,
  revoked_at      INTEGER
);

-- Le nom est unique DANS un site, pas globalement.
CREATE UNIQUE INDEX probes_site_name ON probes(site_id, name COLLATE NOCASE);

-- Réglages modifiables depuis l'interface, qui priment sur l'environnement.
CREATE TABLE settings (
  key        TEXT PRIMARY KEY,
  value      TEXT NOT NULL,
  updated_at INTEGER NOT NULL
);
```

### 🔴 Deux colonnes de langue, parce que ce sont deux questions

Les confondre laisse le défaut entier. `users.ui_locale` est une **préférence
d'affichage** : elle suit le compte, pas le navigateur — sans elle, changer de
poste ramenait l'anglais et deux personnes sur le même hub le voyaient chacune
dans sa langue. `sites.report_locale` est une **propriété du client** : le
classeur part chez lui, sa langue n'appartient pas à l'employé qui appuie sur le
bouton — sans elle, le même client recevait deux rapports dans deux langues
selon qui avait cliqué.

⚠️ **Les deux sont NULLables, et `NULL` n'est pas une erreur** : c'est « rien de
réglé », donc le comportement d'avant — langue du navigateur pour l'interface,
`fr` pour le classeur. Un hub en service ne change pas de comportement en se
mettant à jour, et aucune migration n'impose une langue à un parc existant.

⚠️ **Aucune contrainte ne restreint la valeur en base.** La lecture pardonne
(`report_i18n::resolve_locale` : inconnu, vide ou absent → `fr`) parce qu'un
rapport ne doit jamais échouer sur un réglage illisible. L'écriture, elle,
refuse en `400` tout ce qui n'est pas exactement `fr`, `en` ou `es` : un réglage
accepté puis jamais appliqué se découvrirait sur le document remis au client.

`COLLATE NOCASE` sur les noms : « Durand » et « durand » sont le même site.
Sans ça, un doublon de casse crée deux parcs distincts et personne ne comprend
pourquoi la moitié des sondes a disparu.

Supprimer un site n'est pas prévu tant qu'il porte des sondes — le hub répond
`409`. Aucune suppression en cascade dans ce projet.

Le jeton de sonde est haché comme un mot de passe. Une base volée ne donne pas
le droit d'écrire au nom des sondes.

## 5. Tampon hors ligne (côté sonde) ✅ implémenté

Le tampon (`export_buffer.rs`) est la mémoire courte de la sonde entre deux
écritures réussies. **Il ne se vide qu'après confirmation de la destination** :
perdre les points parce qu'elle ne répond pas, c'est perdre la trace de
l'incident qu'on voudrait analyser — et la 1.1.5 le faisait, `buffer.clear()`
étant appelé *avant* l'écriture.

Cinq propriétés le tiennent, et elles sont **acquises** :

1. **Rien ne quitte le tampon avant confirmation.** L'écriture emporte un
   lot ; seuls les `n` points confirmés sont retirés, **par la tête**. Les points
   nés pendant l'écriture restent en attente — les retirer par un décompte global
   les emporterait sans qu'ils aient jamais été envoyés. Un échec ne retire rien
   du tout et allonge le repli.
2. **Persistance disque** — `buffer.ndjson` dans le répertoire de config, relu au
   démarrage : une coupure de courant pendant l'incident n'efface pas la trace de
   l'incident. L'écriture est **atomique** (fichier temporaire puis renommage),
   sans quoi un arrêt brutal laisserait un tampon tronqué. Elle a lieu toutes les
   dix secondes, et **forcée à l'arrêt propre** — réécrire cent mille lignes
   chaque seconde coûterait plus cher que le service lui-même. Le prix de ce délai
   est un éventuel rejeu de quelques secondes déjà écrites : sans conséquence,
   Influx écrasant un point de mêmes mesure, étiquettes et horodatage.
   ⚠️ Une ligne illisible du fichier est **ignorée**, pas fatale : mieux vaut
   rejouer ce qui reste lisible que refuser de démarrer.
3. **Borné explicitement** — `MAX_POINTS = 100 000` points **et** `MAX_AGE = 24 h`.
   Au débordement on jette **les plus anciens**, et le nombre exact est à la fois
   rendu à l'appelant et journalisé, en distinguant les deux causes (trop vieux /
   trop nombreux). Un tampon qui déborde en silence ment sur la complétude des
   données.
4. **Horodatage préservé** — l'horodatage est lu dans la ligne Line Protocol au
   moment où elle entre dans le tampon, et conservé tel quel. L'instant courant ne
   sert qu'à mesurer l'âge : un point rejoué retombe au bon endroit dans le
   graphe, jamais à l'heure de l'envoi.
5. **Repli exponentiel** — 1 s, doublé à chaque échec, **plafonné à 60 s**, remis à
   zéro par la première écriture réussie. On ne martèle pas un Influx qui
   redémarre.
6. **Lots bornés** — un lot, ce sont les points **les plus anciens**, au plus
   `MAX_BATCH_POINTS` = 5 000 points **et** `MAX_BATCH_BYTES` = 512 Kio de
   corps : sous les 2 Mio des hubs déjà déployés, sous le 1 Mio par défaut d'un
   nginx placé devant, et dans les 10 s de la requête sur une liaison lente. Un
   lot par seconde vide un tampon plein (100 000 points) en une vingtaine de
   secondes. 🔴 Avant la correction, le lot était **tout** le tampon : au-delà
   de ~2 Mo, le hub le refusait en `413` et la sonde le renvoyait à l'identique
   chaque minute — le tampon ne se vidait plus jamais.
7. **Un `413` allège le lot, il ne le répète pas — mais seulement s'il tient à
   la taille.** Un lot de plusieurs points de plus de `TOO_LARGE_FLOOR` = 64 Kio
   refusé comme trop volumineux est retenté à la seconde suivante deux fois
   plus petit, sans repli et sans rien retirer. La borne remonte par
   doublements après dix lots réussis d'affilée, jusqu'à 512 Kio, mais ne
   retente une taille déjà refusée qu'après dix minutes : au pire six refus par
   heure contre une limite fixe, et une limite levée est retrouvée sans
   redémarrer.
8. **Un `413` sur un petit corps est une panne, pas une taille.** À 64 Kio ou
   moins — un point fait 100 à 200 octets, aucune limite sensée ne descend si
   bas — c'est un relais mal réglé : repli exponentiel, rien d'allégé, **rien
   d'écarté**. 🔴 Sans cette règle, derrière un relais qui répondait `413` à
   tout, le lot tombait à un point puis chaque point était écarté : ~610 points
   détruits par heure en recette.
9. **Un point seul n'est écarté que si sa taille est établie comme cause** :
   il dépasse 64 Kio **et** il est plus gros que tout corps déjà accepté depuis
   le démarrage. Il est alors retenté `MAX_TOO_LARGE_REFUSALS` = 3 fois, avec
   repli, puis **écarté** avec un avertissement au journal (taille et début de
   la ligne) : il bloquerait sinon toute la file derrière lui. Jamais un lot
   entier n'est écarté, et jamais un point ordinaire — la sonde n'en produit
   aucun au-delà d'un Kio.

⚠️ **Une seule chose vide le tampon sans avoir écrit** : l'utilisateur qui coupe
lui-même l'export (hormis la ligne géante du point 9 — plus de 64 Kio, ce que
la sonde ne produit jamais elle-même). C'est explicite, journalisé avec le nombre de points
abandonnés, et réservé à ce cas — **une panne, elle, ne fait jamais oublier**.

La profondeur du tampon remonte au hub à chaque battement (`buffered_points`,
§3) : une sonde qui accumule sans livrer se voit **avant** qu'on découvre le trou
dans les graphes.

## 6. Ce que la sonde stocke

Dans `app_config.json`, section `hub`, chiffrée par le scellement existant
(`secrets.rs`, marqueur `enc:v1:`) :

```json
{ "url": "https://…", "probe_id": "…", "name": "…",
  "site_id": "…", "site": "…", "token": "enc:v1:…",
  "influx": { "url": "…", "org": "…", "bucket": "…", "token": "enc:v1:…" } }
```

La sonde a besoin de `site_id` et `site` en local parce que **c'est elle qui
écrit les tags** sur ses points. Après un renommage de site côté hub, elle
récupère la nouvelle valeur dans la réponse au battement de cœur :

```json
{ "ok": true, "name": "Paris", "site_id": "…", "site": "Durand" }
```

Sans ce retour, une sonde continuerait d'écrire l'ancien nom indéfiniment après
un renommage — et le tag lisible divergerait de l'interface, ce qui est pire que
de ne pas l'avoir.

Le mot de passe du compte n'est **jamais** écrit sur disque : il sert une fois,
à l'enrôlement.

## 7. Configuration du hub

**Principe : on configure dans l'application, pas dans l'environnement.** Une
valeur qui vit dans un `.env` demande d'éditer un fichier, de redémarrer le
conteneur, et se perd à la première migration de machine. On a SQLite : les
réglages y vivent, modifiables depuis l'interface, sauvegardés avec le reste.

### Ce qui reste hors de la base — et pourquoi

Seulement ce qui est nécessaire **pour atteindre l'interface**, sans quoi on ne
pourrait rien configurer du tout :

| | Rôle |
|---|---|
| `--host`, `--port` | où écouter. Défauts `0.0.0.0`, `8080`. |
| `--config-dir` | où vit la base. Défaut `/data/lanprobe`. |
| `<config-dir>/influx-operator-token` | jeton opérateur Influx, **lu dans un fichier du volume**, pas dans l'environnement — il est généré au premier démarrage par l'entrypoint, ce n'est pas un réglage utilisateur. **Ne sort jamais du hub.** |

Aucune variable d'environnement n'est requise. Celles qui existent (`INFLUX_URL`,
`INFLUX_ORG`, `INFLUX_BUCKET`, `INFLUX_ADVERTISE_URL`) restent acceptées comme
**valeurs initiales** au premier démarrage, pour qui préfère préconfigurer ; dès
qu'un réglage est écrit en base, la base gagne.

### Ce qui est réglable dans l'interface (table `settings`)

| Clé | Défaut | Effet |
|---|---|---|
| `influx_url` | `https://127.0.0.1:8086` | où le hub joint Influx |
| `influx_org`, `influx_bucket` | `lanprobe` | org et bucket |
| `influx_advertise_url` | déduit | URL remise **aux sondes** (voir plus bas) |
| `retention_days` | `0` (illimité) | rétention du bucket, appliquée via l'API Influx |
| `heartbeat_interval_secs` | `60` | cadence demandée aux sondes |
| `report_days` | `7` | durée de conservation des **fichiers** de rapport (§23) |

Changer `retention_days` applique la nouvelle rétention au bucket. **Réduire la
rétention supprime des données** : l'interface doit le dire explicitement et
demander confirmation, en nommant la durée qui sera perdue. Un réglage qui efface
sans le dire est un piège.

### ⚠️ `report_days` est le seul réglage de rétention dont le défaut n'est pas « illimité »

`retention_days` et `inventory_days` valent `0` = illimité, et leur réduction
exige une confirmation nommant la durée perdue : y toucher efface des **mesures
qu'on ne peut pas refaire**.

Un rapport, lui, se **régénère** — les relevés restent en base, seul le classeur
disparaît. Le défaut sûr s'inverse donc. Et il y a une raison de plus : un volume
qui accumule les classeurs SLA de tous les clients pendant deux ans est le tas le
plus sensible que le hub sache produire, et le seul qui reste sur disque.

Deux conséquences, et elles vont dans des sens opposés :

- **Réduire `report_days` ne demande aucune confirmation.** L'écran dit combien
  de fichiers seront purgés ; il ne fait pas signer. Une confirmation qui ne
  protège rien apprend à cliquer sans lire.
- 🔴 **`0` n'est pas « illimité » ici : la valeur est refusée**, en `409`, avec un
  message qui dit pourquoi. Quelqu'un la mettra par analogie avec les deux autres
  réglages et obtiendra le seul réglage du produit qui laisse s'accumuler
  indéfiniment des données de clients sur le disque. Minimum `1`.

  ⚠️ **`409`, et non `400` comme ce paragraphe l'a d'abord écrit.** Les dix-huit
  autres réglages refusent une valeur invalide en `409` — `DbError::Conflict`,
  une seule sortie dans `settings.rs::put`. Faire diverger cette clé seule aurait
  donné au même formulaire deux chemins d'erreur pour le même geste, et le second
  n'aurait été exercé que par la clé la plus récente. Aligner les dix-huit autres
  sur `400` aurait cassé une API déjà livrée. Le contrat suit donc le code :
  c'est le code qui a dix-huit précédents.

⚠️ La purge ne touche **que le fichier**. L'entrée d'historique, elle, n'est
jamais purgée — c'est tout l'objet du §23.

### L'URL annoncée n'est pas l'URL interne

Le hub joint Influx sur `127.0.0.1` ; une sonde sur le LAN, non. Renvoyer l'URL
interne à l'enrôlement produirait une sonde qui s'enrôle avec succès puis
n'écrit jamais rien — la panne la plus pénible à diagnostiquer, parce que tout
paraît avoir marché.

**Un conteneur ne peut pas connaître son port publié.** Avec `-p 9086:8086`, le
processus ne voit que `8086` ; Docker ne lui communique jamais le `9086`. Aucune
détection automatique n'est possible — la seule réponse honnête est de rendre la
valeur réglable et vérifiable.

**Ordre de résolution de l'URL annoncée :**
1. valeur réglée **dans l'interface web** (`settings['influx_advertise_url']`) —
   c'est elle qui gagne ;
2. sinon `INFLUX_ADVERTISE_URL`, si fournie au premier démarrage ;
3. sinon, l'hôte de l'en-tête `Host` de la requête d'enrôlement, avec le port
   Influx. La sonde vient de joindre le hub à cette adresse — Influx est sur la
   même machine, c'est le meilleur pari disponible ;
4. journaliser laquelle des trois a été retenue.

Le repli sur l'en-tête `Host` évite d'imposer une variable obligatoire à qui
monte le conteneur : ports standards et pas de reverse proxy, ça marche sans
rien régler. Les ports remappés se corrigent dans l'interface, sans redémarrage.

### `POST /api/settings/influx-advertise/test` — authentification : session

Le hub tente de joindre `/health` à l'URL annoncée et rend le verdict :

```json
{ "url": "https://192.168.1.10:9086", "reachable": true, "source": "settings" }
```

Sans ce test, une URL fausse produit exactement la panne qu'on cherche à éviter :
une sonde qui s'enrôle, apparaît dans l'interface, et n'écrit rien. Avec lui,
l'erreur est visible **avant** d'enrôler quoi que ce soit, à l'endroit où on la
corrige. `source` vaut `settings`, `env` ou `host_header` — pour que le
diagnostic dise d'où vient la valeur, pas seulement qu'elle est mauvaise.

`GET`/`PUT /api/settings/influx-advertise` lisent et écrivent la valeur.
L'écran d'enrôlement **affiche l'URL exacte** qui sera remise à la sonde : une
valeur qu'on ne découvre qu'en lisant les logs est une valeur que personne ne
vérifie.

### TLS auto-signé côté Influx

Influx est servi en HTTPS avec un certificat auto-signé généré au premier
démarrage. La sonde doit donc pouvoir **épingler ou accepter explicitement** ce
certificat. La réponse d'enrôlement inclut son empreinte :

```json
"influx": { "url": "…", "org": "…", "bucket": "…", "token": "…",
            "tls_fingerprint_sha256": "AB:CD:…" }
```

**Le hub calcule cette empreinte à partir du certificat présenté pendant le
handshake TLS vers `influx_url`** — jamais en lisant un fichier sur disque. Le
certificat d'Influx vit dans son propre volume, à un chemin qui ne regarde pas le
hub : en dépendre coupleraient deux composants qui n'ont aucune raison de
partager leur arborescence, et casserait le jour où Influx tourne ailleurs.
Recalculée à chaque démarrage, mise en cache — un certificat renouvelé se
propage aux sondes au battement de cœur suivant.

Épingler l'empreinte vaut mieux que désactiver la vérification : on garde
l'authentification du serveur sans exiger une autorité de certification que
personne n'a dans un réseau local.

## 8. Influx vu depuis les réglages

L'utilisateur ne doit **jamais avoir à administrer Influx**. Le bucket et l'org
sont créés au premier démarrage. Mais il doit pouvoir aller voir ses données —
donc les réglages exposent, en lecture : URL, org, bucket, version, état de
santé, taille occupée, et le nombre de séries.

### `POST /api/influx/read-token` — authentification : session

Génère un jeton **en lecture seule** sur le bucket, à coller dans Grafana.
Affiché **une seule fois** — le hub n'en garde que l'identifiant, pour pouvoir le
révoquer. Sans ce bouton, « voir ses données » s'arrête à savoir où elles sont.

`GET /api/influx/read-tokens` liste les jetons émis (identifiant, description,
date), `DELETE /api/influx/read-tokens/{id}` en révoque un.

## 9. Rotation des jetons d'écriture

**Il n'y a pas une clé de bucket : il y a une clé par sonde.** Une sonde
compromise se révoque seule, les autres continuent d'écrire. Une clé partagée
aurait imposé de redéployer tout le parc à la première machine volée.

Deux actions distinctes, parce qu'elles ne répondent pas au même besoin :

### `POST /api/probes/{id}/rotate` — hygiène

1. le hub crée un nouveau jeton d'écriture et le stocke comme **en attente** ;
2. la réponse au **battement de cœur suivant** le transporte, avec un numéro de
   version : `{ "influx": { …, "token_version": 3 } }` ;
3. la sonde renvoie `influx_token_version` dans ses battements suivants ;
4. **c'est seulement à la réception de cet accusé** que le hub détruit l'ancien
   jeton dans Influx.

Détruire avant l'accusé couperait toute sonde éteinte au mauvais moment — elle
se réveillerait avec un jeton mort et sans moyen d'en obtenir un autre.

### `POST /api/probes/{id}/revoke-token` — compromission

L'ancien jeton est détruit **immédiatement**, le nouveau attend le prochain
contact. La sonde ne peut pas écrire dans l'intervalle : c'est le comportement
voulu — quand une clé fuit, on coupe d'abord et on rétablit ensuite.

L'interface doit présenter les deux avec leur conséquence écrite. Confondre les
deux donnerait soit des sondes coupées par une rotation de routine, soit une clé
compromise qui reste valide tant que la machine volée ne rappelle pas —
c'est-à-dire indéfiniment.

Ni l'une ni l'autre ne supprime la moindre mesure.

### Remise en service à distance

Le cas réel : la sonde est à l'autre bout du pays et personne ne peut s'y rendre.

**Clé d'écriture fuitée** — après `revoke-token`, le lien de la sonde avec le hub
est **intact** : au battement de cœur suivant elle reçoit sa nouvelle clé et se
remet à écrire. Aucune intervention, un trou d'un battement.

**Machine compromise** — il ne faut surtout pas qu'elle se répare seule, c'est
l'intérêt de la révoquer. Il faut donc une action humaine sur place, aussi légère
que possible :

### `POST /api/probes/{id}/reenroll-code` — authentification : session

Émet un code d'enrôlement **rattaché à la sonde existante** (mêmes règles que
`/api/enroll-codes` : 8 caractères, 15 minutes, usage unique). La personne sur
place le saisit dans l'app — huit caractères dictés au téléphone, sans compte ni
compréhension du système.

La sonde revient avec **le même `probe_id`, donc tout son historique**. Un
`DELETE` suivi d'un nouvel enrôlement aurait créé une seconde sonde et coupé les
courbes en deux à la date de l'incident — précisément quand on veut comparer
l'avant et l'après.

Le ré-enrôlement remplace le jeton de sonde **et** le jeton d'écriture Influx :
les identifiants de la machine compromise ne valent plus rien.

## 10. Tunnel inversé — ABANDONNÉ

⚠️ **Décision du propriétaire, 2026-08-28 : on ne le construit pas.** Il ne veut
pas l'interface de la sonde dans le hub, seulement pouvoir la piloter — ce que
la file de commandes (§14) fait sans ouvrir de canal permanent.

C'est aussi le meilleur choix côté sécurité : le tunnel aurait fait du hub une
machine capable d'atteindre l'intérieur de chaque réseau client en permanence.
La file de commandes ne fait rien tant que personne ne demande rien.

Ce qui suit est conservé pour mémoire, au cas où le besoin d'une interface
temps réel réapparaîtrait.

### Ancienne étude

Objectif : cliquer sur une sonde dans le parc et **piloter la vraie LanProbe du
site** — scan, ports, speedtest — depuis le navigateur, sans VPN ni port ouvert
chez le client.

La moitié du travail est déjà faite : `lanprobe-server` sert **l'intégralité** de
l'interface LanProbe en HTTP+WebSocket. L'obstacle est le sens de la connexion —
la sonde est derrière le NAT du client, le hub ne peut pas l'appeler.

**Approche : tunnel inversé sur le canal existant.** La sonde garde une
connexion sortante vers le hub (le battement de cœur en pose déjà la base), et
le hub y multiplexe les requêtes du navigateur.

⚠️ **Ça change la nature du produit côté sécurité, et il faut le traiter comme
tel.** Aujourd'hui une sonde compromise ne peut qu'écrire de fausses mesures.
Avec le tunnel, qui prend la main sur le hub peut **piloter les outils réseau de
tous les sites** — scanner, sonder les ports, depuis l'intérieur de chaque
réseau client. Conditions minimales : désactivé par défaut, activable **par
sonde**, révocable, et chaque session journalisée.

À cadrer pour lui-même, pas à greffer.

## 11. Audit et comptes

### Deux journaux, à ne pas confondre

**Journal technique** (fait) — requêtes, codes, présence du cookie de session,
`X-Forwarded-Proto`. Va sur la sortie standard, se perd au redémarrage. Sert au
diagnostic. Sans lui, un « je n'arrive pas à me connecter » est indiagnosticable :
le serveur répond correctement à tous les tests et personne ne voit ce que le
client a réellement envoyé.

**Journal d'audit** (à faire) — en base, consultable dans l'interface : qui s'est
connecté, qui a enrôlé ou révoqué une sonde, fait tourner une clé, changé la
rétention. Acteur, action, cible, date, résultat. Jamais de secret.

Deux règles sans lesquelles il ne sert à rien :

1. **Les échecs sont journalisés autant que les réussites.** Un journal qui
   n'enregistre que les succès ne montre jamais une tentative d'intrusion — il
   montre celui qui a fini par entrer.
2. **Ajout seul.** Aucune route ne supprime une ligne d'audit, pas même pour un
   administrateur. Un journal qu'on peut nettoyer ne prouve rien.

### Rôles

La table `users` porte déjà `role` ; il manque la gestion et l'application.

| Rôle | Peut |
|---|---|
| `admin` | tout, y compris les comptes et la rétention |
| `operator` | enrôler, renommer, déplacer, faire tourner les clés |
| `viewer` | consulter |

`viewer` est le rôle qui manque le plus en entreprise : montrer le parc à un
client ou à un collègue sans qu'un clic révoque une sonde.

L'application des rôles se fait **côté serveur**, route par route. Une interface
qui se contente de masquer les boutons ne protège rien.

### Rôle exigé par chaque route

Le rôle minimum est appliqué par middleware après authentification. Les rôles
sont ordonnés : `viewer < operator < admin`, et une route ouverte à `operator`
est donc aussi ouverte à `admin`.

⚠️ **La portée de site (§17) s'AJOUTE au rôle, elle ne le remplace pas** : un
lecteur restreint à un site reste un lecteur sur ce site. Les routes marquées
« portée » ci-dessous sont celles dont le `{id}` du chemin désigne **une sonde**
ou **un site** ; elles vivent derrière **deux** gardes séparés — un par nature
d'objet, parce que le paramètre porte le même nom et ne désigne pas la même chose
— et un objet hors portée y rend `404`.

| Route | Rôle | Note |
|---|---|---|
| `GET /api/status`, `POST /api/setup`, `POST /api/login`, `POST /api/login/passkey/{start,finish}`, `POST /api/logout` | — | authentification propre |
| `POST /api/probes/enroll`, `.../write`, `.../heartbeat`, `.../scans`, `.../config` | — | code d'enrôlement, ou jeton de sonde en `Authorization: Bearer` (§12, §16) |
| `POST /api/pair`, `POST /api/devices/token` | — | code d'appairage, ou secret d'appareil en `Authorization: Bearer` (§22) |
| `GET /api/sites` | `viewer` | accepte aussi les identifiants du compte (Basic) |
| `GET /api/me`, et les routes `/api/me/*` — mot de passe, TOTP, clés d'accès, **codes d'appairage et appareils** | `viewer` | chacun agit sur **son** compte, quel que soit son rôle (§19, §22) |
| `GET /api/probes` | `viewer` | |
| `GET /api/settings`, `GET /api/settings/influx-advertise`, `GET /api/influx` | `viewer` | aucune de ces réponses ne porte de secret. 🔴 Compte restreint à des sites : `GET /api/settings` **réduite** (`heartbeat_interval_secs`, `notify_events`, `realtime_*`, `report_days`), les deux autres en `403` (§ 27, A12) |
| `GET /api/notifications/subscriptions` | `viewer` | |
| `GET /api/probes/{id}/metrics`, `/uptime`, `/inventory`, `/sla`, `/sla.csv`, `/public-ips` | `viewer` | **portée** |
| `GET /api/packages`, `POST /api/packages/{p}/fetch`, `GET /api/packages/{p}/file` | `operator` | distribuer un installeur prolonge l'enrôlement (§24) |
| `POST /api/sites` | `operator` | |
| `PATCH`/`DELETE /api/sites/{id}`, `POST /api/sites/{id}/archive` | `operator` | **portée** |
| `POST`/`GET /api/sites/{id}/reports` | `viewer` | **portée** — §23 |
| `GET /api/reports/{id}`, `GET /api/reports/{id}/file` | `viewer` | **portée**, par le site du rapport — §23 |
| `PUT /api/networks/label` | `operator` | nommer un réseau est une conduite de parc : le libellé se retrouve dans tous les rapports. Le `site_id` du corps est vérifié contre la portée — `404` sinon, et `404` aussi si le site n'existe pas |
| `POST /api/enroll-codes`, `GET /api/enroll-codes/pending` | `operator` | le code y figure **en clair** pendant sa validité |
| `PATCH`/`DELETE /api/probes/{id}`, `POST .../archive` | `operator` | **portée** |
| `POST /api/probes/{id}/rotate`, `/revoke-token`, `/reenroll-code` | `operator` | **portée** |
| `POST /api/probes/{id}/realtime` | `operator` | **portée** — arme le mode temps réel, minuterie comprise |
| `POST /api/probes/{id}/monitors/remove`, `/monitors/revive` | `operator` | **portée** — §20 |
| `GET`/`POST /api/probes/{id}/commands` | `operator` | **portée** — la lecture aussi : la file nomme ce qu'on a déclenché sur le réseau d'un client (§14) |
| `POST /api/settings/influx-advertise/test` | `operator` | émet une requête sortante |
| `PUT /api/notifications/subscriptions` | `operator` | |
| `PUT /api/settings`, `PUT /api/settings/influx-advertise` | `admin` | la rétention en fait partie |
| `POST /api/influx/read-token`, `GET`/`DELETE /api/influx/read-tokens[/{id}]` | `admin` | un jeton qui quitte le hub |
| `GET`/`POST /api/users`, `PATCH /api/users/{username}`, `POST /api/users/{username}/password` | `admin` | |
| `GET /api/audit` | `admin` | |
| `GET /api/notifications`, `PUT`/`DELETE /api/notifications/{smtp,webhook}`, `POST /api/notifications/test` | `admin` | |
| `POST /api/backup`, `GET /api/backups`, `POST /api/backup/restore`, `POST /api/backup/restore/{file}` | `admin` | une archive porte **toute** la base, portée comprise : la remettre revient à donner le parc entier |

Un refus rend `403` avec `{ "error": "rôle insuffisant pour cette action" }`
— et **écrit une ligne d'audit** `access.denied`. Un `401` renverrait à l'écran
de connexion, où se reconnecter ne changerait rien.

Le rôle est **relu à chaque requête**, jamais figé dans la session : une
rétrogradation ou une désactivation prend effet tout de suite, y compris pour
qui garde son onglet ouvert. Désactiver un compte invalide donc aussi ses
sessions en cours.

L'enrôlement par identifiants de compte (`POST /api/probes/enroll` avec
`username`/`password`/`site`) vérifie lui aussi le rôle : `403` en dessous
d'`operator`. Sans ce contrôle, le chemin scripté contournait tous les autres.
Et la portée (revue RSSI, N4) : un compte restreint à des sites n'enrôle que
dans un site **existant de sa portée**, et n'en crée aucun — `403` sinon, que le
site existe ou non, pour ne pas révéler les clients du hub.
De même, `POST /api/sites` répond `403` à un compte restreint : le site
naîtrait hors de sa portée, invisible et inutilisable pour lui.

### Comptes — `admin`

**Aucune route ne supprime un compte.** On désactive : la ligne reste, parce
que le journal d'audit la nomme. Trois refus (`409`) protègent le dernier
accès : pas d'auto-rétrogradation, pas d'auto-désactivation, pas de
désactivation ni de rétrogradation du dernier administrateur actif.

```
GET    /api/users
       → [ { "username": "admin", "role": "admin",
             "created_at": 1787788800, "disabled_at": null,
             "all_sites": true, "sites": [] } ]

POST   /api/users
       { "username": "claire", "password": "…", "role": "viewer",
         "all_sites": false, "sites": ["<site_id>"] }      ← portée facultative
       → 201 { "username": "claire", "role": "viewer",
               "created_at": …, "disabled_at": null,
               "all_sites": false, "sites": ["<site_id>"] }
       400 rôle inconnu · 400 all_sites:true ET une liste · 404 site inconnu
       409 nom déjà pris · 409 mot de passe < 8 caractères · 409 admin restreint

PATCH  /api/users/{username}
       { "role": "operator" }   et/ou   { "disabled": true }
       et/ou   { "all_sites": true }                 ← tous les sites
       ou      { "all_sites": false, "sites": [...] } ← ces sites ; [] = RIEN
       et/ou   { "demo": true | false }              ← compte de démonstration (§ 27)
       → 200 <le compte, forme ci-dessus>
       400 rôle inconnu · 400 all_sites:true ET une liste
       404 compte inconnu · 409 dernier admin / soi-même · 409 admin restreint
       409 demo sur un admin · 409 rôle admin pour un compte démo

POST   /api/users/{username}/password
       { "password": "…" }  → 200 { "ok": true }
       404 compte inconnu · 409 mot de passe < 8 caractères

DELETE /api/users/{username} → 405, et il en sera toujours ainsi.
```

Le hash du mot de passe n'apparaît dans aucune réponse.

🔴 **`{"sites": []}` ne veut plus dire « tous les sites »** depuis la v31 : il
restreint à RIEN. « Tous » se dit `{"all_sites": true}` (§ 17). `sites` sans
`all_sites` vaut `all_sites: false` ; `all_sites: false` sans `sites` garde la
liste déjà en base.

### Journal d'audit — `admin`, lecture seule

```
GET /api/audit?limit=&before_id=&actor=&action=
    → { "entries": [ { "id": 42, "at": 1787788800, "actor": "admin",
                       "action": "probe.revoke", "target": "<probe_id>",
                       "outcome": "success" | "failure",
                       "detail": "…" | null } ],
        "next_before_id": 37 | null }
```

`limit` vaut 100 par défaut, plafonné à 500. La pagination va à rebours :
`before_id` reprend là où la page précédente s'est arrêtée. Un `OFFSET`
rejouerait des lignes déjà vues dès qu'une ligne s'ajoute pendant la lecture.
`next_before_id` n'est rendu que si la page est pleine — sinon l'interface
afficherait un « suivant » qui ne mène à rien.

`actor` vaut `null` quand aucun compte n'est en cause, et **la saisie n'est
jamais recopiée** — ce champ reçoit un jour un mot de passe tapé dans la
mauvaise case.

### 🔴 Trois réponses à « qui », pas deux

| Affiché | En base | Ce que ça veut dire |
|---|---|---|
| le compte | `actor = 'claire'` | quelqu'un l'a fait |
| `système` | `actor IS NULL`, `actor_kind = 'system'` | **le hub** l'a fait : sauvegarde planifiée, rétention |
| `anonyme` | `actor IS NULL`, `actor_kind IS NULL` | **on ne sait pas qui** : connexion sur un compte inconnu, ou ligne d'avant la v29 |

« Anonyme » dit une chose précise : un humain qu'on n'a pas pu identifier. Une
sauvegarde planifiée, elle, n'a été demandée par personne. Les afficher pareil
faisait chercher qui s'était connecté pour un geste que personne n'a fait — et
au pire lire une fausse alerte de sécurité.

⚠️ **Une marque, pas un faux acteur.** Écrire `actor = 'système'` aurait suffi à
l'affichage et créé deux pièges : un vrai compte nommé « système » deviendrait
indiscernable, et le filtre par acteur les mélangerait.

⚠️ **Les lignes d'avant la v29 restent « anonyme ».** On ne peut pas savoir
après coup laquelle était une sauvegarde planifiée sans le DEVINER depuis
l'action — exactement ce qu'on refuse de faire à l'affichage. La colonne est
donc ajoutée sans `DEFAULT` et sans reprise.

⚠️ Une valeur d'`actor_kind` que la version chargée ne connaît pas se lit
**inconnue**, jamais brute et jamais prise pour « système » : ce serait
affirmer que le hub a fait quelque chose dont on ne sait rien. Même règle qu'à
l'origine d'une commande (§ 26).

⚠️ Les gestes de la **ligne de commande** (`lanprobe-web backup`,
`disable-totp`…) sont encore journalisés sans acteur ni marque, avec « ligne de
commande » en détail : ils s'affichent donc « anonyme ». Ce n'est pas le hub qui
agit — c'est un humain qu'on ne sait pas nommer — et leur donner une troisième
marque n'a pas été tranché.

### Le nom de la cible, à côté de son identifiant

```json
{ "target": "9f2c…", "target_name": "Durand" }
{ "target": "site-parti-a-la-benne", "target_name": null }
```

Une ligne d'audit portait un identifiant nu : exact, mais illisible — on ne
savait pas de quel client on parlait sans aller le chercher ailleurs.

⚠️ **L'identifiant reste affiché.** C'est lui le fait : il ne change jamais, et
c'est lui qui permet de recouper deux lignes. Le nom vient **à côté**.

⚠️ **Un nom qui n'existe plus ne s'invente pas.** Site supprimé, sonde partie,
compte parti : `target_name` vaut `null` et l'écran montre l'identifiant seul.
Jamais « inconnu » déguisé en nom, jamais un trou.

🔴 **Le nom est résolu à la LECTURE, donc c'est celui d'aujourd'hui** — et c'est
l'inverse du choix fait pour l'origine d'une commande (§ 26), où le nom de
l'appareil est figé à l'instant du geste. Les deux sont justes pour des raisons
différentes : l'audit sert à retrouver *de quoi* on parle maintenant (« c'est
quel client, ce site ? »), l'origine d'une commande sert à dire *qui* l'a lancée
à l'époque. **Ne pas les « harmoniser »** un jour de ménage.

⚠️ La résolution se fait en **une passe pour toute la page** — deux requêtes
`IN (…)`, sondes et sites —, jamais une jointure par ligne : un journal grossit
sans fin et une recherche par ligne se paierait à chaque lecture.

⚠️ Seuls les sites et les sondes sont résolus. Le reste des cibles se lit déjà :
un nom de compte EST le compte, un nom d'archive se lit, une adresse IP se lit.

**Aucune route ne supprime une ligne, et il n'y a pas de purge par
ancienneté.** `DELETE /api/audit` rend `405`. Un journal qu'on peut nettoyer ne
prouve rien, et quelques dizaines d'octets par geste d'opérateur ne justifient
pas d'inventer un chemin d'effacement.

Actions journalisées : `auth.setup`, `auth.login`, `auth.logout`,
`access.denied`, `user.create`, `user.role`, `user.password`, `user.disable`,
`user.enable`, `site.create`, `site.rename`, `site.delete`, `enroll.code`,
`probe.enroll`, `probe.reenroll`, `probe.reenroll_code`, `probe.update`,
`probe.revoke`, `probe.rotate`, `probe.revoke_token`, `settings.update`,
`settings.retention`, `settings.advertise`, `influx.read_token.create`,
`influx.read_token.revoke`, `notify.webhook`, `notify.smtp`,
`notify.unconfigure`, `notify.subscription`, `notify.test`, `probe.down`,
`probe.up`, `probe.command`, `probe.monitor_remove`, `probe.monitor_revive`,
`probe.public_ip_changed`, `probe.archive`, `probe.unarchive`, `site.archive`,
`site.unarchive`, `user.scope`, `user.password_reset_cli`, `backup.create`,
`backup.restore`, `backup.retention`, `device.pair_code`, `device.pair`,
`device.rename`, `device.revoke`, `device.rotate`, `device.refused`,
`device.archive`, `device.unarchive`,
`report.request`, `report.download`, `report.purge`, `package.fetch`,
`package.download`.

⚠️ **Deux actions volontairement ABSENTES de cette liste.**

- **Le renouvellement du jeton d'accès d'un appareil** (`POST /api/devices/token`,
  §22) ne s'écrit pas. Quatre-vingt-seize lignes par jour et par téléphone, dans
  un journal en ajout seul et **sans purge par ancienneté**, noieraient les lignes
  qui comptent. On journalise l'appairage, le renommage, la rotation, la
  révocation et les **refus** — des événements rares, dont chacun signifie
  quelque chose. Un refus, lui, s'écrit : c'est `device.refused`, avec son motif
  dans `detail`.
- **La suppression d'une entrée de rapport** n'existe pas, donc n'a pas d'action.
  `report.purge` nomme la disparition du **fichier**, pas de l'entrée (§23).

**Jamais de secret dans une ligne.** Ni jeton de sonde, ni jeton de lecture, ni
code d'enrôlement, ni mot de passe, ni URL de webhook. Les réglages, eux, y
figurent en clair : la table `settings` n'en contient aucun, par construction.

## 12. Inventaire réseau — le détail va en SQLite, pas dans Influx

Validé avec le propriétaire : il veut **le détail complet** des scans de ports,
des machines découvertes et des speedtests, pas seulement des compteurs.

### Pourquoi pas InfluxDB

Un scan de ports n'est pas une métrique, c'est **un inventaire daté**. Une
latence est une valeur par instant — Influx est fait pour ça. « Le port 22 est
ouvert sur 192.168.1.5 » est un fait, pas une mesure.

Et le ranger dans Influx casse à l'échelle. Influx crée une série par
combinaison d'étiquettes : avec `ip` + `port`, un scan d'un /24 dont chaque
machine expose une vingtaine de ports fabrique **~5 000 séries pour un seul site
et un seul scan**. Multiplié par les sites et par les machines qui changent
d'adresse au fil des mois, la base ralentit puis sature. C'est le mode de panne
classique d'InfluxDB, et il ne se voit pas avant qu'il soit trop tard.

### Répartition

```
Influx  → ce qui varie en continu : latence, débits, disponibilité, état internet
SQLite  → ce qui est un inventaire : ports ouverts, hôtes découverts,
          adresses MAC, constructeurs, noms d'hôte, résultats de speedtest
```

Le compteur reste dans Influx pour la courbe (« 3 ports ouverts hier, 7
aujourd'hui ») ; le détail est à un clic derrière. Et « toutes les machines avec
le 3389 ouvert, tous sites confondus » devient une requête SQL triviale, là où
elle serait une horreur en Flux.

### Schéma

```sql
CREATE TABLE scans (               -- une exécution
  scan_id    TEXT PRIMARY KEY,
  probe_id   TEXT NOT NULL REFERENCES probes(probe_id),
  kind       TEXT NOT NULL,        -- 'ports' | 'discovery' | 'speedtest'
  started_at INTEGER NOT NULL,
  cidr       TEXT
);

CREATE TABLE scan_hosts (          -- une machine vue lors d'un scan
  scan_id    TEXT NOT NULL REFERENCES scans(scan_id),
  ip         TEXT NOT NULL,
  hostname   TEXT, mac TEXT, vendor TEXT, latency_ms INTEGER,
  scanned_at INTEGER,              -- quand CETTE machine (v28)
  profile_id TEXT,                 -- avec quel profil (v30), SANS clé étrangère
  PRIMARY KEY (scan_id, ip)
);

CREATE TABLE scan_ports (          -- un port ouvert
  scan_id TEXT NOT NULL REFERENCES scans(scan_id),
  ip      TEXT NOT NULL,
  port    INTEGER NOT NULL,
  proto   TEXT NOT NULL,           -- 'tcp' | 'udp'
  service TEXT,
  PRIMARY KEY (scan_id, ip, port, proto)
);

CREATE TABLE speedtests (
  scan_id       TEXT PRIMARY KEY REFERENCES scans(scan_id),
  engine        TEXT, server_name TEXT,
  download_mbps REAL, upload_mbps REAL,
  latency_ms    INTEGER, jitter_ms REAL
);

CREATE INDEX scan_ports_lookup ON scan_ports(port, proto);
CREATE INDEX scan_hosts_ip     ON scan_hosts(ip);
```

On enregistre **un scan par exécution**, jamais un état courant écrasé : c'est ce
qui permet de répondre à « quels ports étaient ouverts le 12 mars » et « quelle
machine est apparue cette semaine ». Un inventaire sans historique ne répond
qu'au présent, qu'on pouvait déjà observer.

### `POST /api/probes/{id}/scans` — authentification : jeton de sonde

Troisième flux, en plus de l'écriture Influx et du battement de cœur. La sonde
publie le résultat complet d'un scan. Corps : `kind`, `started_at`, `cidr`, la
liste des hôtes et de leurs ports ouverts, ou le résultat de speedtest.

Le hub **ne dérive pas** le compteur Influx de ce message : la sonde continue de
l'écrire elle-même. Deux chemins pour la même valeur finiraient par diverger.

### Purge

L'inventaire grossit. Une rétention lui est propre (`settings['inventory_days']`,
défaut `0` = illimité) — et comme pour la rétention Influx, **la réduire supprime
des données** : même confirmation explicite exigée, côté serveur comme côté
interface.

### 🔴 Les ports sont FUSIONNÉS par machine — c'est un inventaire, pas un instantané

`GET /api/probes/{id}/inventory?kind=ports` ne rend **pas** le dernier scan :
il rend l'inventaire **composé machine par machine** (`merged_ports_inventory`).
Pour chaque adresse, le scan le plus récent **qui parle d'elle** gagne.

La raison : chaque publication crée un scan entier côté hub, et l'écran
n'affichait que le dernier. Ça tenait parce que la sonde republie toutes les
machines qu'elle connaît — mais **une sonde qui redémarre repart sans
mémoire** : sa première publication ne porte qu'une machine, et toutes les
autres sortaient de l'écran. Encore en base, invisibles jusqu'à un nouveau
scan. Décision de Benjamin (02/10) : « pour la sonde on repart à zéro après un
reboot, mais c'est bien d'avoir l'histo visible sur le hub. »

🔴 **C'est la date par machine qui rend la fusion honnête.** Sans elle, une
ligne vieille de trois semaines serait indiscernable d'une ligne fraîche, et
l'écran affirmerait un état courant qu'il n'a pas. Elle est affichée à côté de
chaque machine, et une machine sans date **le dit**.

🔴 **Les ports d'une machine se remplacent EN BLOC**, jamais en s'ajoutant : un
port fermé depuis le dernier scan doit DISPARAÎTRE de la ligne. Les fusionner
ferait croire à des portes ouvertes qui ne le sont plus — exactement l'inverse
du service rendu. D'où la jointure sur le `scan_id` gagnant **et** l'adresse,
et non sur la seule adresse.

⚠️ **Par machine ET par sonde.** Deux sondes peuvent légitimement voir la même
adresse sur deux réseaux différents ; un scan de l'une ne touche à rien chez
l'autre.

⚠️ **Rien ne s'efface.** Les scans précédents restent en base : on change ce
que l'écran compose, pas ce qu'on garde. `prune_inventory` (rétention) demeure
le seul chemin qui supprime.

⚠️ `scan_id` et `started_at` restent ceux de la **dernière publication** — ils
disent quand le hub a entendu parler des ports de cette sonde pour la dernière
fois, ce qui est toujours vrai. La forme de la réponse est inchangée : un
lecteur qui n'affiche que `hosts` et `ports` n'a rien à adapter.

⚠️ **Une découverte ne fusionne pas.** Un balayage répond pour tout un réseau
d'un coup : son dernier résultat est la réponse entière, et une machine absente
y veut dire « elle n'a pas répondu », pas « on ne l'a pas regardée ». Un scan de
ports, lui, s'accumule machine par machine.

✅ **Le rapport SLA lit le même inventaire fusionné depuis le 02/10**, et
l'ordre dans lequel il y est venu fait partie de la règle : son onglet « ports »
datait chaque ligne avec le `started_at` du LOT, donc lui servir la fusion
d'abord aurait fait passer une machine vue il y a trois semaines pour
fraîchement scannée — la fusion ramène justement de vieilles machines. Les
lignes ont donc été datées **machine par machine** d'abord, la fusion branchée
ensuite. Qui refait ce chemin ailleurs doit le refaire dans cet ordre.

Le branchement tient dans `sla_payload::build`, **producteur unique** du corps
du rapport : les deux générateurs de classeur — `web-ui/src/lib/sla-report.ts`
et `crates/lanprobe-web/src/report_xlsx.rs` — reçoivent le même ensemble de
machines sans qu'aucun des deux ne connaisse la fusion.

⚠️ Une machine **sans date** écrit « date inconnue » (`probe.scanned_unknown`)
dans la cellule, pas un tiret ni une case vide : dans un classeur remis à un
client, les deux se lisent comme un oubli d'export. Même parti pris pour
« sans profil ». Le classeur emploie **les libellés de l'écran** — deux
formulations pour le même manque laisseraient croire à deux cas différents.

⚠️ L'onglet « ports » porte aussi le **profil de scan**, en colonne 4, **avant**
les colonnes de port : il qualifie ce que la liste de ports veut dire. « 443
seul » sous le profil Web et « 443 seul » sous le profil Complet ne disent pas
la même chose, et le lecteur doit le savoir avant de lire la liste. La règle des
quatre cas est `scanProfileLabel` (`web-ui/src/lib/portscan-profiles.ts`), que
le navigateur appelle et dont le hub porte la jumelle `libelle_profil` — leur
accord est tenu par l'épreuve de parité des classeurs.

### La date de scan est portée par CHAQUE machine

```json
"hosts": [
  { "ip": "10.0.8.1",  "scanned_at": 1790000000 },
  { "ip": "10.0.8.50", "scanned_at": null }
]
```

🔴 **`scans.started_at` et `scan_hosts.scanned_at` sont deux faits différents,
et il ne faut jamais les confondre :** le premier dit **quand ce lot a été
publié**, le second **quand cette machine a été scannée**.

La distinction est née d'un effet de bord : la sonde publie désormais **toutes**
les machines qu'elle connaît à chaque scan de ports — sans quoi le hub, qui
n'affiche que le dernier scan, perdait les précédentes. Le `started_at` du
rapport est donc commun à tout le lot, et dater les lignes avec lui faisait
afficher « scanné à l'instant » pour une machine scannée une heure plus tôt.
Une valeur plausible et fausse, c'est-à-dire la pire.

⚠️ **Une machine sans date reste sans date.** Les lignes d'avant la v28 du
schéma n'en ont pas, et une sonde antérieure n'en envoie pas : la colonne est
ajoutée **sans `DEFAULT`**, et l'écran écrit « date inconnue ». Même arbitrage
qu'à l'origine d'une commande (§ 26) : inventer une valeur est pire que n'en
donner aucune.

⚠️ Une **découverte** ne date pas ses machines : elles ont toutes été vues dans
le même balayage, et `started_at` répond déjà. `scanned_at` y reste nul plutôt
que de recopier le lot — une recopie se mettrait à ressembler à un fait propre à
la machine.

⚠️ Côté interface, les dates sont résolues en **une passe** pour la page
(`hostScanDates`). Un scan d'un /24 donne des centaines de machines : chercher
la date dans `hosts` à chaque ligne affichée ferait un parcours par ligne.

### Le profil employé est porté par CHAQUE machine

```json
"hosts": [
  { "ip": "10.0.8.1",  "profile_id": "web",  "profile_name": "Web" },
  { "ip": "10.0.8.50", "profile_id": "cams", "profile_name": null },
  { "ip": "10.0.8.99", "profile_id": null,   "profile_name": null }
]
```

🔴 **Sur la machine, pas sur le rapport**, et pour la même raison que la date :
la sonde publie toutes les machines qu'elle connaît à chaque scan de ports, et
deux d'entre elles ont pu être scannées avec deux profils différents. Un profil
au niveau du lot attribuerait à l'une le profil de l'autre.

🔴 **L'identifiant est le fait, le nom n'est qu'une commodité.** Seul
`scan_hosts.profile_id` est rangé en base ; `profile_name` est résolu **à la
lecture** par une jointure sur `portscan_profiles` (`latest_scan`). Recopier le
nom à l'écriture le figerait à l'instant du scan et le ferait diverger au
premier renommage du profil.

⚠️ **`profile_name` nul = profil supprimé depuis** : la jointure exige
`deleted_at IS NULL`, et l'écran affiche alors l'identifiant seul. On ne rend
pas le nom de la pierre tombale — l'unicité du nom ne vaut que parmi les
profils vivants, donc un profil neuf peut l'avoir repris avec une autre liste de
ports derrière, et le technicien irait lire la mauvaise liste.

⚠️ **`profile_id` nul = aucun profil**, et l'écran le dit (« sans profil »).
C'est le cas d'un scan lancé depuis la fenêtre de la sonde sans en choisir, et
celui des lignes d'avant la v30 : la colonne est ajoutée **sans `DEFAULT`**.
Afficher un profil par défaut dirait d'un scan qu'il a eu un réglage que
personne ne lui a donné.

⚠️ **Aucune clé étrangère vers `portscan_profiles`.** Un `REFERENCES` ferait
tomber l'enregistrement d'un scan dont le profil n'est pas encore descendu sur
la sonde, ou vient d'être supprimé sur le hub : un scan qui a bien eu lieu
serait perdu pour une question d'étiquette. Les ports font foi, pas le profil —
c'est déjà la règle côté sonde, qui ne valide pas le `profile_id` d'une
commande.

⚠️ Une **découverte** n'a pas de profil : elle ne scanne aucun port, et lui en
attribuer un ferait croire à un scan de ports qui n'a pas eu lieu.

### Le compte de ports ouverts dit sa famille

🔴 « 8 ports ouverts » ne dit pas ce qu'on regarde. Huit services TCP et une
machine qui ne répond qu'en UDP ne se vérifient pas de la même façon, et le
chiffre seul laisse le technicien deviner laquelle des deux il a sous les yeux.
La ligne écrit donc `8 ports ouverts · 4 TCP · 4 UDP`.

🔴 **La notation est celle de l'app iOS** (`PortScanWording.ports(total:tcp:udp:)`),
à la virgule près — côté hub, c'est `portCountWording` dans `port-count.ts`.
Deux surfaces du même produit qui comptent de deux façons font douter des deux.
Les deux règles déjà tranchées s'appliquent ici sans retouche :

- une **seule** famille ne se répète pas : « 2 ports · 2 TCP » dit deux fois la
  même chose, on écrit « 2 ports TCP ouverts » (d'où `ports_count_tcp` et
  `ports_count_udp`, qui laissent chaque langue accorder la phrase entière —
  « TCP » et « UDP », eux, ne se traduisent jamais) ;
- un protocole qu'on ne sait pas nommer **compte dans le total** sans étiquette
  inventée. Le total peut donc DÉPASSER `tcp + udp`, et c'est pour ça qu'il est
  porté à part et non recalculé comme une somme à l'affichage.

⚠️ Le hub ajoute une garde que l'app n'a pas : à `total = 0`, la famille ne
s'écrit pas. Sans elle, `tcp === total` serait vrai pour deux zéros et l'écran
attribuerait au TCP une absence de port ouvert.

## 13. Notifications

### Deux canaux, pas cinq

```
SMTP              l'e-mail
webhook générique Slack, Discord, Teams, ntfy, Gotify… tous acceptent un POST JSON
```

Un webhook paramétrable avec deux modèles préremplis (Slack, Discord) couvre
l'écosystème entier, et le cas maison ou Mattermost marche sans toucher au code.
Cinq intégrations dédiées auraient cinq fois plus de surface à maintenir pour
le même résultat.

### Le difficile n'est pas le canal, c'est le déclencheur

Notifier « sonde hors ligne » condamne la fonctionnalité : un portable qu'on
referme émet une alerte à chaque fois. Trois alertes inutiles et l'utilisateur
coupe tout — et le jour où un vrai site tombe, personne ne le voit.

1. **Transitions, pas états.** « Paris est passée hors ligne », une fois. Pas un
   rappel par minute tant qu'elle l'est.
2. **Délai avant alerte**, 5 minutes par défaut. Une sonde qui redémarre ne
   réveille personne.
3. **Le retour est notifié aussi.** Une alerte sans son « c'est revenu » oblige
   à aller vérifier à la main, donc on cesse de les lire.
4. **Activable par sonde ou par site.** Un poste de test n'alerte pas, la baie
   d'un client si.

Même logique que les alertes de disponibilité Taskori, pour les mêmes raisons.

### ⚠️ Les secrets ne vont pas dans `settings`

La section 7 pose que la table `settings` ne contient **aucun secret** et que
`GET /api/settings` peut donc être rendue telle quelle. Un mot de passe SMTP et
une URL de webhook (qui est elle-même un secret porteur) violent les deux.

Ils vivent dans un stockage scellé à part, chiffré par le mécanisme existant
(`secrets.rs`, marqueur `enc:v1:`), **jamais renvoyé par l'API**. L'interface
affiche « configuré » ou « non configuré », avec un bouton de test — jamais la
valeur.

## 14. Fiche d'une sonde : cinq onglets ✅ implémenté (six, avec les commandes)

Demandé par le propriétaire : la fiche reprend ce que fait LanProbe, et permet
de le **déclencher à distance**.

```
Tableau de bord   la vue actuelle — état, latence, internet, débits
Surveillance      les cibles surveillées, ajout et retrait
Speedtest         historique des tests, et lancer un test
Scan de ports     inventaire par machine, et lancer un scan
Découverte        machines vues sur le réseau, et relancer une découverte
```

### Déclencher à distance sans tunnel

Le battement de cœur est **déjà** un canal du hub vers la sonde. Sa réponse
transporte donc une **file de commandes** :

```json
{ "ok": true, …, "commands": [
  { "id": 42, "kind": "port_scan", "args": { "ip": "192.168.1.10" } },
  { "id": 43, "kind": "add_monitor", "args": { "ip": "192.168.1.1" } }
]}
```

La sonde exécute, publie le résultat (§12 pour les inventaires, Influx pour les
séries) et accuse chaque `id` au battement suivant. Le hub retire les commandes
accusées ; une commande sans accusé au bout de trois battements est marquée
échouée plutôt que rejouée indéfiniment.

**Latence : jusqu'à un intervalle de battement.** Pour un scan ou un speedtest
qui dure plusieurs minutes, c'est invisible. Le tunnel inversé (§10) ne devient
nécessaire que pour l'interface temps réel de la sonde — voir les résultats
défiler pendant qu'ils arrivent. Construire la file d'abord donne l'essentiel
pour une fraction du travail.

⚠️ **Une commande est une action sur le réseau d'un client.** Un scan de ports
lancé depuis le hub part de l'intérieur du LAN surveillé : réservé à `operator`,
journalisé à l'audit avec son auteur, et jamais rejoué automatiquement.

### Ce que le hub expose

Toutes ces routes sont réservées à `admin`, sauf les abonnements — `viewer` en
lecture, `operator` en écriture, parce que régler l'alerte d'un site est une
conduite de parc et non une administration du hub.

```
GET /api/notifications
    → { "delay_secs": 300,
        "smtp": { "configured": true, "host": "smtp.example.org", "port": 587,
                  "security": "starttls", "username": "hub",
                  "password_set": true, "from": "hub@…", "to": ["ops@…"] },
        "webhook": { "configured": true, "template": "discord" } }
```

**Ni l'URL du webhook ni le mot de passe SMTP n'apparaissent** — jamais, sur
aucune route. Les autres champs SMTP sont rendus parce qu'ils ne sont pas des
secrets et qu'un formulaire d'édition qui les cacherait obligerait à tout
retaper à chaque correction de port.

Un canal non configuré rend `{ "configured": false, "unreadable": <bool> }`.
`unreadable: true` veut dire qu'une valeur scellée existe mais ne s'ouvre plus
— volume restauré sans son `secret.key`. L'interface doit le dire : « configuré
mais illisible » n'est pas « jamais réglé », et la réponse n'est pas la même.

```
PUT    /api/notifications/webhook
       { "url": "https://…", "template": "generic" | "slack" | "discord" }
       → 200 <même corps que GET>   ·   400 URL ou modèle invalide

PUT    /api/notifications/smtp
       { "host": "smtp.example.org", "port": 587,
         "security": "none" | "starttls" | "tls",
         "username": "hub" | null, "password": "…" | null,
         "from": "hub@example.org", "to": ["ops@example.org"] }
       → 200 <même corps que GET>
       400 serveur, expéditeur, port ou destinataire manquant, chiffrement inconnu

DELETE /api/notifications/{webhook,smtp}
       → 200 <même corps que GET>, canal dé-configuré.
       Aucune ligne n'est supprimée : la valeur scellée est vidée.

POST   /api/notifications/test
       → { "channels": [ { "channel": "webhook", "attempted": true,
                           "ok": false, "error": "le webhook a répondu 404 : …" },
                         { "channel": "smtp", "attempted": false,
                           "ok": false, "error": null } ] }
```

Le test envoie un **vrai** message sur chaque canal configuré. `attempted:
false` veut dire « canal non configuré » : on ne prétend pas avoir essayé.

`security` par défaut vaut `starttls`, `template` vaut `generic`.

**Champ absent ≠ champ à `null`.** L'interface n'a jamais vu l'URL du webhook
ni le mot de passe SMTP : les lui faire renvoyer pour corriger un port
reviendrait à les effacer un jour sur deux. Omettre `password` ou `url` garde
la valeur déjà scellée ; envoyer `null` (ou `""`) la retire. À la première
configuration, `url` est obligatoire — il n'y a rien à conserver.

```
GET /api/notifications/subscriptions
    → { "sites":  [ { "site_id": "…", "name": "Durand", "enabled": true } ],
        "probes": [ { "probe_id": "…", "name": "Paris", "site_id": "…",
                      "site": "Durand",
                      "exception": null,   // ce qui est réglé SUR la sonde
                      "enabled": true } ]  // ce qui s'applique
      }

PUT /api/notifications/subscriptions
    { "scope": "site" | "probe", "scope_id": "…",
      "enabled": true | false | null }
    → 200 { "ok": true }   ·   409 portée inconnue
```

**L'héritage est résolu côté serveur.** `enabled` dit ce qui s'applique,
`exception` dit ce qui est réglé sur la sonde — `null` signifie « suit son
site ». Recalculer cette résolution dans l'interface est exactement l'endroit
où les deux se mettraient à diverger.

`enabled: null` sur une sonde la rend à son site. Ce n'est pas une suppression :
la ligne reste, avec `enabled` à NULL.

`delay_secs` se règle par `PUT /api/settings` sous la clé `notify_delay_secs` —
c'est le seul réglage de notification qui n'est pas un secret, il a donc sa
place dans `settings` comme les autres.

### Ce que la boucle fait, et ce qu'elle ne fait pas

Elle passe toutes les 30 secondes ; c'est `notify_delay_secs` qui décide de la
réactivité, pas la cadence de la boucle. Une sonde est déclarée hors ligne
quand son dernier battement remonte à plus que le délai.

Trois cas se taisent volontairement :

- une sonde **jamais vue** — on ne revient pas d'un état où l'on n'a jamais
  été, et une machine enrôlée qu'on n'a pas encore branchée n'est pas une
  panne ;
- une sonde **révoquée** — elle a cessé d'émettre parce qu'on le lui a demandé ;
- la **première évaluation** d'une sonde — activer les alertes ne rejoue pas
  les pannes en cours. L'interface les montre déjà ; ce qu'on attend d'une
  notification, c'est ce qui change après.

Chaque transition émise écrit une ligne d'audit `probe.down` ou `probe.up`,
dont le `detail` dit quels canaux ont abouti — jamais vers quelle adresse.

### Limites assumées du client SMTP

Écrit à la main (`smtp.rs`) : `EHLO`, `STARTTLS`, TLS implicite (465),
`AUTH LOGIN` et `AUTH PLAIN`, plusieurs destinataires, corps UTF-8 en base64.
Pas de pièce jointe, pas d'OAuth, pas de `DSN`, pas de pipelining. Le
certificat du relais est vérifié contre le magasin de la plateforme —
contrairement à Influx, joint en local sur un certificat auto-signé dont le hub
épingle l'empreinte, un relais SMTP est une machine distante quelconque, et
accepter n'importe quel certificat livrerait le mot de passe au premier
intermédiaire venu.

## 15. Ce que la sonde raconte d'elle-même ✅ implémenté

Le battement de cœur transporte, en plus de son état :

```json
{ "public_ip": "88.120.x.x", "interface": "en0",
  "local_ips": ["10.6.8.42/24"], "gateway": "10.6.8.1" }
```

L'IP publique s'affiche sur la ligne du parc — c'est elle qui identifie le site
d'un coup d'œil et qui trahit un changement d'opérateur ou une bascule sur un
lien de secours. L'interface et les adresses locales vont sur le tableau de bord
de la sonde, comme dans l'app.

⚠️ **L'IP publique ne se redemande pas à chaque battement.** La connaître exige
un appel sortant vers un service tiers ; le faire toutes les minutes pour chaque
sonde du parc, c'est marteler un service gratuit et publier son trafic. La sonde
la met en cache et la relève :

- quand la **passerelle ou une IP locale** change — ⚠️ changer de réseau Wi-Fi garde
  souvent le **même nom d'interface** (`en0` reste `en0`), l'interface seule ne suffit
  donc pas : c'était le défaut d'origine, l'adresse pouvait rester fausse six heures ;
- à chaque **transition d'état internet** (`offline` → `online`) — on vient de
  raccrocher, souvent sur un autre lien ;
- quand le **hub le demande** (`recheck_public_ip`, ci-dessous) ;
- sinon toutes les **6 heures**, en dernier recours.

⚠️ **Plancher : au plus un relevé forcé toutes les 5 minutes par sonde.** Une sortie
multi-WAN en répartition de charge alterne l'adresse source à chaque battement ; sans
plancher on martèlerait le service tiers, ce que le TTL long cherchait justement à
éviter. Le plancher est un compteur en mémoire, pas un réglage.

### `recheck_public_ip` — le hub détecte, la sonde mesure

Le hub compare l'adresse source du battement à celle du battement précédent. Si elle a
changé, il ajoute `"recheck_public_ip": true` à sa réponse.

⚠️ **L'adresse vue par le hub n'est JAMAIS enregistrée.** Le battement peut sortir par
la route par défaut alors que les mesures sont liées à une autre interface : on
retomberait sur une adresse plausible et fausse au milieu de mesures honnêtes, c'est-à-dire
sur le défaut que le relevé par interface source corrige déjà. Le hub déclenche, la
sonde mesure.

⚠️ **Ce déclencheur est muet quand le hub est dans le LAN des sondes** — l'adresse source
est alors privée et ne dit rien de l'adresse publique. C'est le cas courant en
auto-hébergement ; les déclencheurs locaux ci-dessus le couvrent.

Une sonde antérieure à ce champ l'ignore et garde son comportement : dégradation, pas
panne.

### `trusted_proxies` — réglage, table `settings`

Liste de CIDR séparés par des virgules. Vide (défaut) : on lit l'adresse de la socket et
on **ignore** `X-Forwarded-For`. Renseignée : on remonte l'en-tête de droite à gauche et
on s'arrête au premier saut hors liste.

⚠️ Sans ce réglage, deux échecs symétriques : derrière un reverse proxy toutes les sondes
portent l'adresse du proxy ; en acceptant l'en-tête naïvement, n'importe qui forge la
sienne — l'en-tête est écrit par le client.

⚠️ **`0.0.0.0/0` et `::/0` sont REFUSÉS.** C'est la saisie naturelle de qui se dit « je suis
derrière un proxy, je ne connais pas sa plage, j'autorise tout » — et elle rend **tous** les
sauts de confiance : le hub retiendrait le premier de la chaîne, celui que le client écrit
lui-même. Le réglage aurait l'air posé sans plus rien protéger. Aucun montage n'en a besoin :
un proxy local s'écrit `127.0.0.1/32`, et sur socket unix il n'y a pas d'adresse de pair.
Une plage réelle, même large, reste acceptée — on refuse le fourre-tout, pas la permissivité
assumée.

⚠️ Une liste dont **aucune** entrée n'est un CIDR lisible est refusée elle aussi : les entrées
fautives sont écartées pour qu'un réglage à moitié juste protège le reste, mais une faute de
frappe sur la seule entrée donnerait une liste vide, c'est-à-dire un réglage silencieusement
inerte.

### Historique des adresses

Le hub tient un intervalle par adresse : `public_ip`, `interface`, `gateway`,
`local_subnet`, `confirmed_from`, `confirmed_until`. L'identité réseau y est un
**instantané figé** : après un changement, elle décrit le réseau tel qu'il était.

⚠️ **`confirmed_until` est le dernier battement ayant CONFIRMÉ l'adresse, pas l'instant
où le changement a été détecté.** Un battement sans adresse — une sonde sans accès
internet — ne prolonge rien. Conséquence, et c'est tout l'intérêt : **le trou entre le
`confirmed_until` d'un intervalle et le `confirmed_from` du suivant EST la zone
indéterminée**. Une coupure suivie d'un retour sur la **même** adresse lui est imputée ;
une coupure suivie d'une adresse **différente** n'est imputée à personne.

Le SLA par adresse en découle sans cas particulier, et ses pourcentages ne totalisent
volontairement pas 100 % : le reste est la part assumée d'inconnu. Un « 99,2 % » collé à
la mauvaise adresse a l'air normal et personne ne le remet en cause — c'est le mode de
panne que ce projet refuse partout ailleurs.

Les libellés de réseau (« Maison », « Bureau ») vivent dans une table séparée, clé
`(site_id, public_ip, gateway)` : ils survivent à la purge des intervalles et se réappliquent quand
le réseau revient. La passerelle fait partie de la clé parce que deux réseaux derrière un
même opérateur partagent l'adresse publique.

⚠️ **Rien de tout cela ne va dans InfluxDB** (§12) : une étiquette par adresse ferait une
série par adresse, et un poste itinérant en voit des dizaines.

Le hub garde la **dernière valeur connue** avec sa date : une sonde hors ligne
doit continuer d'afficher l'adresse qu'elle avait, pas un tiret. C'est justement
quand elle ne répond plus qu'on veut savoir où elle était.

### Champs ajoutés à `GET /api/probes`

```json
"public_ip": "88.120.0.1",      // null si inconnue
"public_ip_at": 1756339200,     // date du CHANGEMENT, pas du dernier battement
"interface": "en0",
"local_ips": ["10.6.8.42/24"],  // toujours un tableau, [] si inconnu
"gateway": "10.6.8.1"
```

Ces valeurs ne repassent **jamais** à vide une fois connues, quel que soit le
statut de la sonde. Un changement d'IP publique produit une ligne d'audit
`probe.public_ip_changed` avec l'ancienne et la nouvelle valeur.

### Quelle interface la sonde mesure — et comment on la désigne sans écran

Les champs `interface`, `gateway` et `local_ips` ci-dessus n'existent que si une
interface a été **désignée**. Sans désignation, la sonde suit la route par défaut
du système et ne rapporte **ni passerelle ni adresses locales** : la colonne
« Passerelle » du rapport SLA et les libellés de réseau (§15) restent vides à
jamais. En mode graphique le choix se fait à l'écran ; **sans écran, il n'existait
aucun moyen de choisir** — ni option, ni commande.

```
lanprobe-server interfaces          # liste : nom, adresse, passerelle, état
lanprobe-server run    --interface en0
lanprobe-server enroll --interface en0 --hub … --code …
```

⚠️ **La liste n'est pas un confort.** Sans écran, choisir à l'aveugle n'est pas un
choix : c'est elle qui rend l'option utilisable. Elle imprime l'adresse et la
passerelle à côté de chaque nom, faute de quoi on ne reconnaît pas le bon lien sur
une machine qui en expose dix-huit — le cas d'un hôte Docker ordinaire.

L'option n'est déclarée que sur les **deux commandes qui agissent**. Globale, elle
était acceptée puis ignorée en silence par `status` et `forget` : une option qui a
l'air prise en compte et ne fait rien est exactement le défaut qu'on corrige. Le
nom est retenu (`selected_interface` dans `app_config.json`) et relu **avant** tout
démarrage de tâche — une mesure sortie par la mauvaise interface est pire qu'une
mesure absente, elle a l'air normale.

⚠️ **Deux règles asymétriques, et l'asymétrie est le sujet :**

| Cas | Comportement |
|---|---|
| nom **demandé** en ligne de commande, inconnu | **échec immédiat**, en listant les interfaces qui existent |
| nom **enregistré** devenu introuvable | **gardé**, et signalé par un avertissement |

Sans écran, une faute de frappe ne se voit pas : retomber en silence sur « aucune
interface » donnerait une sonde qui **a l'air configurée et ne l'est pas**. À
l'inverse, un adaptateur USB débranché ou un VPN arrêté revient — l'oublier
rendrait la sonde muette sur son réseau sans rien dire, et refuser de démarrer
l'empêcherait de mesurer pour un câble.

### Ce que la liste d'interfaces dit d'un lien

| Champ | Sens |
|---|---|
| `is_up` | état **opérationnel** (RFC 2863) : la porteuse est là, le câble est branché |
| `admin_up` | drapeau **administratif** `UP` : l'interface est activée |
| `gateway` | passerelle **portée par cette interface**, ou rien |

⚠️ **Les deux états ne se confondent pas, et ne se fondent pas en un seul
booléen.** Le drapeau `UP` reste vrai sur un lien sans porteuse : un `docker0`
débranché s'affiche `<NO-CARRIER,…,UP>` avec `state DOWN`. « Activé, sans
porteuse » envoie vérifier le câble ; « inactif » envoie l'activer. Un booléen
unique ne distinguait pas les deux gestes — et `is_up` valait `true` **en dur**,
donc une interface débranchée se présentait comme active, exactement là où on la
choisit à l'aveugle.

C'est ce que la liste rend lisible en un mot, et l'état est la première chose à
lire : `actif`, `activé, sans porteuse` (vérifier le câble) ou `inactif`
(l'activer). Choisir une interface débranchée donne une sonde muette, et le
diagnostic part alors dans toutes les directions sauf la bonne.

⚠️ `state UNKNOWN` compte comme opérationnel, et c'est une décision : le noyau
l'emploie pour les liens sans détection de porteuse — tun, tap, WireGuard — le plus
souvent fonctionnels. Les compter éteints fabriquerait une panne, l'erreur
symétrique de celle qu'on corrige.

⚠️ **La passerelle n'est rendue qu'à l'interface qui la porte.** `ip route show
default` décrit la route par défaut de la **machine**, pas celle de l'interface
interrogée : la recopier sur toutes attribuait la même passerelle aux cinq `veth*`
et aux douze `br-*` d'un hôte Docker, dont ceux qui n'ont pas d'adresse. Une
passerelle en face d'un `veth` invite à le choisir, et une sonde posée sur le
mauvais lien mesure faux sans jamais le dire. Ailleurs : **rien**, pas de valeur
« neutre » — une absence doit se lire comme une absence.

🔴 **Limite connue, écrite parce qu'elle est connue : `is_up` et `admin_up` sont
encore codés en dur à `true` sur macOS et sur Windows.** Seul Linux lit l'état réel
du lien. `networksetup -getinfo` n'expose pas l'état de la porteuse, et la sonde de
production tourne sur macOS : le rattrapage est un chantier à part. En attendant,
sur ces deux plateformes, ces deux champs n'apprennent **rien** — les lire comme un
diagnostic serait se fier à une constante. La passerelle, elle, y est déjà correcte :
les deux systèmes l'interrogent par interface.

### Ce que la sonde n'écrit pas

⚠️ **Un échec local ne s'écrit jamais comme une panne de la cible.** Trois
situations font sauter le relevé plutôt que d'inventer une réponse :

- une **bascule de profil réseau** en cours — l'adresse est brièvement absente ;
- l'**interface choisie n'a pas d'IPv4** — câble débranché, lien tombé, bail DHCP
  perdu ;
- les **sockets ICMP sont épuisés**, typiquement par un scan réseau en cours.

Le deuxième cas écrivait `alive: false` pour **chaque cible surveillée, une fois
par seconde**, jusque dans Influx et donc dans le rapport SLA remis au client.
C'est un fait sur **notre** machine, pas sur la cible. Un faux rouge invente une
panne et fait déplacer quelqu'un pour rien : il use la confiance dans l'outil plus
vite qu'un faux vert. « Ne rien inscrire vaut mieux qu'inscrire une panne qui n'a
pas eu lieu » — et sauter le relevé évite le mauvais lien tout autant que
d'inventer un verdict, sans fabriquer d'incident.

Ces trous se lisent ensuite comme ce qu'ils sont : de l'**indéterminé** dans la
couverture du §3, jamais de l'indisponibilité.

### État du rattachement, côté app — `cmd_hub_status`

```json
"state": "off" | "ok" | "degraded" | "broken",
"last_beat_at": 1787914000,   // dernier battement RÉUSSI, conservé en panne
"last_error": null,
"buffered_points": 0
```

⚠️ **`degraded` et `broken` ne se confondent pas.** `degraded` se répare seul au
retour du lien ; `broken` signifie que le hub a **refusé le jeton** — la sonde est
révoquée et réessayer ne servira jamais à rien. Les mélanger laisserait attendre
indéfiniment une reconnexion impossible.

## 16. Configuration des sondes remontée au hub ✅ implémenté

Demandé le 28/08 : le hub connaît l'identité d'une sonde, pas sa configuration.
Si la machine meurt, on ré-enrôle et **on reconfigure tout de mémoire**.

La sonde remonte donc, avec son battement de cœur : cibles surveillées, profils
de scan de ports, interface sélectionnée, planification. Le hub les stocke, les
inclut dans sa sauvegarde, et les **repose** à la sonde après un ré-enrôlement.

Deux bénéfices distincts : une sonde devient **remplaçable**, et on voit d'un
écran ce que chaque site surveille réellement.

⚠️ **Sans les secrets.** La configuration d'une sonde peut contenir un mot de
passe InfluxDB v1 ou un serveur iperf privé, scellés côté sonde. Ils ne montent
pas : le hub reçoit la configuration expurgée, et la sonde garde les siens au
retour. Remonter les secrets ferait du hub un dépôt de mots de passe de tous les
sites, et de sa sauvegarde une cible autrement plus intéressante — pour un
bénéfice nul, puisqu'une sonde ré-enrôlée peut les redemander à son opérateur.

## 17. Portée par site d'un compte ✅ implémenté

Demandé le 29/08 : un compte doit pouvoir ne voir **que certains sites**, ou
tous. C'est ce qui permet de montrer son parc à un client sans lui montrer ceux
des autres.

```sql
CREATE TABLE user_sites (
  username TEXT NOT NULL REFERENCES users(username),
  site_id  TEXT NOT NULL REFERENCES sites(site_id),
  PRIMARY KEY (username, site_id)
);
```

🔴 **« Tous les sites » est un choix EXPLICITE depuis la v31 : `users.scope_all`.**
Jusqu'à la v30, « aucune ligne » valait « tous les sites ». Or `user_sites` est
en `ON DELETE CASCADE` : supprimer le dernier site d'un compte restreint vidait
sa portée, et le compte voyait alors **tout le parc** — sans message, et pour
toujours sur un téléphone appairé. Un opérateur restreint à un site encore vide
pouvait s'élargir lui-même en supprimant ce site (audit RSSI du 16/11, F1).

| `scope_all` | `user_sites` | Le compte voit |
|---|---|---|
| 1 | (ignorées) | tous les sites, y compris ceux créés plus tard |
| 0 | des lignes | ces sites-là |
| 0 | aucune ligne | **rien** |

- La migration v31 pose `scope_all = 1` sur tout compte qui n'avait aucune
  ligne : **rien ne change pour un hub en service**.
- `create_user` sans portée crée un compte « tous les sites », comme avant. La
  création peut porter la portée (`POST /api/users` avec `all_sites`/`sites`),
  posée dans la même transaction : un compte restreint ne passe jamais, même un
  instant, par « tous ».
- **Choix retenu : « portée vide = rien », et la suppression du site reste
  permise.** Refuser la suppression d'un site encore dans une portée ne
  protégeait qu'un seul chemin — `PATCH {"sites": []}` en ouvrait un autre — et
  aurait fait d'un compte oublié un verrou sur le parc. Fermer la portée à la
  source couvre tous les chemins à la fois ; la cascade reste (migration
  additive), elle n'ouvre plus rien.
- 🔴 **Une portée illisible ferme la porte** : `identity_of` rend `None`, donc
  `401`. Elle retombait sur « tous les sites » — un mutex SQLite empoisonné
  ouvrait le parc à tous les comptes restreints.

⚠️ **Le filtrage se fait en SQL, dans chaque requête**, jamais en écartant des
résultats après coup côté interface. `GET /api/probes`, `/api/sites`,
`/api/probes/{id}/metrics`, l'audit et les abonnements aux alertes doivent tous
respecter la portée — et `GET /api/probes/{id}` d'une sonde hors portée répond
`404`, pas `403` : dire « ça existe mais pas pour vous » révèle déjà l'existence
du site d'un autre client.

⚠️ Un `admin` n'est jamais restreint : il gère les comptes, donc il pourrait
lever sa propre restriction en trois clics. Une limite qu'on peut retirer
soi-même n'est pas une limite, et prétendre le contraire serait pire que ne rien
promettre.

### Ce que la garde garantit — « inconnu » veut dire inconnu

C'est une **propriété du hub**, pas une consigne à répéter route par route :

> Toute route dont le `{id}` désigne une **sonde** ou un **site** rend
> `404 { "error": "sonde inconnue" }` — ou `« site inconnu »` — aussi bien sur un
> objet **inexistant** que sur un objet **hors portée**, **quel que soit le rôle
> de l'appelant, administrateur compris**.

Les deux cas sont **indiscernables**, et c'est le but : distinguer « ça n'existe
pas » de « ça existe mais pas pour vous » apprend déjà l'existence du parc d'un
autre client. Une seule vérification répond donc aux deux questions — l'objet
existe, et l'appelant a le droit de le voir — et rend la même réponse quand l'une
des deux manque.

Deux mécanismes symétriques la portent, et ce sont **deux intergiciels** : un pour
les routes dont le `{id}` du chemin est un `probe_id`, un pour celles dont le
`{id}` est un `site_id`. Un seul intergiciel pour les deux était impossible — le
paramètre porte le même nom et ne désigne pas le même objet, une garde posée sur
tout le routeur aurait cherché une sonde là où passe un site.

⚠️ **La vérification de site était, elle, un appel à la main dans chaque handler**
— `rename_site`, `delete_site`, `archive_site` — et c'est exactement la forme dont
le §17.3 dit qu'elle revient. Une garde qu'il faut penser à écrire finit par être
oubliée : les trois occurrences historiques ci-dessous sont trois handlers où
quelqu'un a oublié d'écrire l'appel. Elle est donc devenue une **couche**, comme
celle des sondes, et par la même raison : un handler ajouté demain en hérite sans
que personne y pense.

⚠️ Il reste des sites qui **ne sont pas dans le chemin** : la création d'un code
d'enrôlement, le libellé de réseau, l'abonnement d'alerte et la **destination**
d'un déplacement de sonde nomment leur site dans le **corps** de la requête. Un
intergiciel ne lit que l'URL — ces quatre-là gardent donc leur appel explicite, et
c'est le seul motif légitime d'en écrire un.

⚠️ **Un handler gardé n'a donc plus à vérifier l'existence pour son propre
compte** : il peut supposer que la sonde du chemin existe. Ce qu'il doit encore
vérifier, c'est ce qui n'est **pas** dans l'URL — l'intergiciel ne lit que le `{id}`
du chemin, et un site nommé dans un corps de requête lui est invisible. C'est
exactement ce que faisait déjà `PATCH /api/probes/{id}` pour sa destination : sans
ce contrôle, un opérateur restreint déplaçait une sonde chez un autre client, et la
perdait de vue au passage.

⚠️ Sur `PUT /api/notifications/subscriptions`, la cible n'est pas dans l'URL et
peut être un site **ou** une sonde : le refus y prend la forme
`404 { "error": "cible inconnue" }`. Même code, même indiscernabilité, message
adapté à ce qu'on ne dit pas.

⚠️ **Effet de bord à connaître : sur un objet inconnu, un corps invalide rend
`404` et non `400`.** La garde est une couche, elle parle **avant** que le corps
de la requête soit lu. C'est le bon ordre — « cette sonde n'existe pas » est la
plus vraie des deux réponses, et corriger son JSON n'aurait rien changé.

### ⚠️ L'exception assumée : les routes à jeton de sonde rendent `401`

`POST /api/probes/{id}/write`, `/heartbeat`, `/scans` et `/config` ne sont **pas**
derrière cette garde et ne doivent pas y passer. Une sonde inconnue, une sonde
révoquée et un mauvais jeton y rendent tous les trois le **même**
`401 { "error": "jeton de sonde invalide" }`.

**Ce n'est pas une incohérence, c'est la même règle appliquée à un autre
interlocuteur.** Ici l'appelant n'a pas de session : il présente un jeton. Lui
répondre `404` sur une sonde inexistante lui apprendrait, par différence, **quelles
sondes existent** — avec un jeton quelconque, on énumère le parc. Le `401`
indiscernable est ce qui l'en empêche. Ne pas « harmoniser » ces quatre routes sur
le `404` des autres.

### 🔴 La règle de test : ces gardes se testent avec un compte `Scope::All`

C'est le cœur du sujet, et ça n'a rien d'un détail d'implémentation.

La garde court-circuitait pour les comptes qui voient tout : l'existence n'était
alors vérifiée que par **effet de bord**, dans le `get_probe` que la vérification
de portée fait pour les comptes **restreints**. Une route qui ne contrôlait rien
elle-même **paraissait** gardée, l'était pour un opérateur, et ne l'était pas pour
l'administrateur — l'utilisateur le plus susceptible de taper un identifiant à la
main dans une URL.

⚠️ **Un test écrit avec un compte restreint reste vert quoi qu'on casse sur ce
chemin.** C'est un angle mort de la suite de tests, pas trois oublis de codage : il
a laissé le **même** défaut revenir trois fois. Tout test de cette garantie doit
donc être écrit avec un compte `Scope::All` — sinon il ne teste rien de ce qui a
cassé, et il redevient rouge le jour où le court-circuit revient.

Même leçon côté site : la vérification de portée d'un site tenait, elle aussi, par
effet de bord — un `UPDATE` qui ne touche aucune ligne finit par se voir. ⚠️ Elle a
donc lâché **exactement là où l'effet de bord n'avait pas lieu** :
`notify_subscriptions.scope_id` ne porte **aucune clé étrangère**, et un
administrateur écrivait en `200` un abonnement d'alerte sur un site inexistant, qui
s'affichait ensuite comme un réglage actif sur un parc imaginaire. Une garantie qui
tient par effet de bord n'est pas une garantie : c'est une coïncidence qui dure.

#### Historique — trois occurrences du même défaut

| Route | Réponse plausible et fausse | Corrigée par |
|---|---|---|
| `POST /api/probes/{id}/monitors/{remove,revive}` | `500 FOREIGN KEY constraint failed` | `f8629b6` |
| `GET /api/probes/{id}/public-ips` | `200 { "intervals": [] }` | `c89ddf2` |
| `GET /api/probes/{id}/commands` | `200 { "commands": [] }` | `9f95a12` |
| `PUT /api/notifications/subscriptions` | `200`, abonnement écrit sur un site inexistant | `9f95a12` |

Les trois premières ont d'abord été corrigées **route par route**, et le défaut est
revenu à chaque fois ailleurs. `9f95a12` l'a repris **au niveau de la garde** : la
quatrième occurrence serait arrivée la semaine suivante. Le coût est d'un
`get_probe` par requête, que quatorze des quinze routes gardées faisaient déjà pour
leur propre compte.

## 18. Ce qu'un rôle ne peut pas faire ne s'affiche pas

Demandé le 29/08 : « cacher les options qu'un user ne peut pas utiliser ».

Un `viewer` voit aujourd'hui le « + » d'ajout de sonde. Il le tente, il se prend
un refus. **Ne pas l'afficher vaut mieux** : un bouton qui refuse apprend une
règle au prix d'une frustration ; un bouton absent ne pose pas la question.

⚠️ **Ça ne remplace pas le contrôle côté serveur, ça s'y ajoute.** Le masquage
est du confort ; la protection reste la vérification de rôle sur chaque route.
Une interface qui cache sans que le serveur refuse ne protège rien du tout.

`GET /api/me` donne le rôle avant le premier clic — c'est ce qui rend le
masquage possible sans sonder une route interdite et salir le journal d'audit.

## 19. Mon compte : mot de passe ✅, TOTP ✅, clés d'accès ✅

Un onglet « Mon compte » dans les réglages, accessible à **tous les rôles** :
changer son mot de passe, activer une double authentification, gérer ses clés
d'accès. Aujourd'hui seul un `admin` peut réinitialiser un mot de passe, et
personne ne peut changer le sien.

### Par ordre de faisabilité

**1. Changer son propre mot de passe** — petit, et manquant. Exiger l'ancien :
une session volée ne doit pas suffire à verrouiller le compte de son
propriétaire.

**2. TOTP** — secret scellé (`secrets.rs`), vérifié à la connexion.

⚠️ **Des codes de secours, ou rien.** Un hub auto-hébergé n'a **aucun** chemin
de réinitialisation : pas d'e-mail de récupération, pas de support. Un
administrateur qui perd son téléphone perd son hub, et la seule issue est
d'éditer SQLite dans le conteneur. Les codes de secours ne sont pas un confort,
ils sont la condition pour que la fonctionnalité soit acceptable.

**3. Passkeys (WebAuthn)** — le plus gros, et **il ne marchera pas partout** :

⚠️ WebAuthn exige un **contexte sécurisé** — HTTPS, ou `localhost`. Or le hub
sert **en clair par défaut**, derrière le reverse proxy de l'utilisateur. Sur une
instance jointe par `http://10.0.30.12:18080`, le navigateur refusera de créer
une clé, quelle que soit la qualité de notre code.

La fonctionnalité doit donc se désactiver d'elle-même et **dire pourquoi** —
« les clés d'accès demandent une connexion HTTPS » — plutôt que d'échouer avec
une erreur de navigateur incompréhensible. Et elle n'est jamais le seul facteur :
un utilisateur qui perd sa clé garde son mot de passe.

### Le masquage ne dispense pas du contrôle

Confirmé par le propriétaire : on cache les boutons **et** on vérifie côté
serveur. Le masquage évite la tentation ; la vérification évite l'accès. Sans la
seconde, il suffit d'appeler la route à la main.

## 20. Surveillances partagées entre l'app et le hub ✅ implémenté

Avant : **la sonde était seule maîtresse de sa liste**. Elle l'annonçait à chaque
battement, le hub en déduisait tout, et une cible **absente de l'annonce était traitée
comme retirée**.

⚠️ **C'est ce qui effaçait en silence ce qu'on ajoutait depuis le hub** : on ajoutait
`8.8.8.8` côté hub, l'app ajoutait `1.1.1.1` de son côté, annonçait sa liste locale — et
`8.8.8.8` disparaissait. Rien n'échouait, rien n'alertait. Constaté en production le
02/09/2026.

### Le principe

⚠️ **Une suppression est un fait EXPLICITE, jamais une absence.**

Même règle que le `confirmed_until` du §15 : ne jamais déduire un fait d'un silence. Là,
« je n'ai pas relevé » était confondu avec « c'était en panne » ; ici, « je ne l'ai pas
annoncée » avec « je l'ai retirée ».

- la liste effective est l'**union** de ce que connaissent l'app et le hub ;
- retirer **écrit une suppression datée**, conservée — c'est elle qui alimente le
  sous-onglet « Retirées » ;
- **réactiver, c'est effacer la suppression**. Le « revive des deux côtés » en découle,
  sans mécanisme dédié.

### Arbitrage — le plus récent gagne

Chaque changement porte une date ; le plus récent l'emporte. Le cas « la sonde était
éteinte » ne demande aucune règle particulière : sa liste est simplement antérieure.

⚠️ **La sonde n'envoie JAMAIS de date, mais une ANCIENNETÉ** (`age_secs`), mesurée sur
l'horloge **monotone** — celle qui ne recule pas, ignore NTP, les changements d'heure et
les réveils de veille. Le hub la convertit dans sa propre référence.

**Aucune horloge n'est jamais comparée à une autre.** Synchroniser les deux a été envisagé
et écarté : ça dépend de NTP, ça dérive, et un portable qui sort de veille saute de
plusieurs minutes.

⚠️ **`age_secs` est bornée à 30 jours, et une valeur négative est refusée.** Hors bornes,
le changement est daté à la réception. Une valeur aberrante — bug, champ corrompu, sonde
malveillante — placerait sinon un changement en 1970 ou dans le futur et gagnerait **tous**
les arbitrages à l'envers.

⚠️ **Limite connue — et elle ne frappe QU'UN des deux chemins.**

La file de la sonde est bien **persistée** (`hub_monitor_changes` dans
`app_config.json`) : un geste fait pendant que le hub est injoignable survit à un
redémarrage de l'app. Ce qui ne survit pas, c'est l'horloge **monotone** sur laquelle
son ancienneté est mesurée — aucune horloge monotone ne survit à l'arrêt d'un
processus. Au redémarrage, le geste repart donc avec l'ancienneté qu'il avait quand elle
a été écrite : **la durée pendant laquelle l'app était arrêtée n'est pas comptée.**

Conséquence : un retrait fait **depuis l'app** alors qu'elle est hors ligne revient
« rajeuni » de la durée de l'arrêt, et peut gagner un arbitrage contre un ajout qui lui
est postérieur dans les faits.

⚠️ **Le retrait fait depuis le hub n'est pas concerné** : il est daté de l'horloge du
hub à la seconde du clic, et écrit en base tout de suite. Les deux chemins ne portent
donc pas le même risque — une raison de plus de passer par la route du hub quand on l'a
sous la main.

C'est une sous-estimation **assumée**. L'alternative — dater sur l'horloge murale — saute
au réveil de veille et se fait corriger par NTP : elle ferait gagner des arbitrages au
hasard, sans que rien ne le signale. Un décalage borné, toujours dans le même sens et
connu vaut mieux qu'un décalage imprévisible.

### Au battement

```json
"monitor_changes": [
  { "target": "10.0.8.20", "action": "add",    "age_secs": 45 },
  { "target": "8.8.4.4",   "action": "remove", "age_secs": 11520 }
]
```

Le hub répond `monitors` (liste effective, retraits compris) et **`monitor_acks`** (les
cibles prises en compte). ⚠️ La sonde ne retire un changement de sa file **qu'une fois
accusé** — même mécanisme que les commandes du §14. Un changement arbitré **perdant** est
quand même accusé : il a été tranché, le réémettre ne changerait rien.

⚠️ **La sonde ne réactive jamais d'elle-même une cible dont la suppression est plus récente
que son état.** Sans cette règle, une app qui redémarre ressuscite ce qu'on vient de
retirer depuis le hub — le défaut d'origine, inversé.

### 🔴 Un état s'émet même vide ; un acte ne s'émet que s'il a eu lieu

Le battement porte deux choses de nature différente, et la règle d'omission n'est
pas la même :

| Champ | À vide | Pourquoi |
|---|---|---|
| `monitors` — ce qui tourne **maintenant** | **émis**, `[]` | un **état**. `[]` veut dire « je ne surveille plus rien », et le hub l'applique |
| `monitor_changes` — ce qui a été **décidé** | omis | des **actes**. Zéro acte n'apprend rien |
| `command_acks` — ce qui a été **exécuté** | omis | idem, et c'est le cas de loin le plus fréquent |

Le hub distingue explicitement le champ **absent** — « je n'en sais rien », une
sonde antérieure au mécanisme, on garde la liste connue — du tableau **vide**, qui
efface. ⚠️ Or la sérialisation omettait le tableau vide, rendant ce « rien » tout
simplement **impossible à dire** : retirer sa dernière cible n'effaçait jamais rien,
et le parc affichait des surveillances mortes indéfiniment. Une absence redevenait
une suppression — le défaut même que ce paragraphe existe pour supprimer, revenu par
le seul cas de la liste vide.

⚠️ **La règle n'est donc pas « tout émettre ».** Un état doit pouvoir dire « rien » ;
un acte n'a rien à dire quand il n'y en a pas. Émettre `[]` pour les actes à chaque
battement et pour tout le parc n'apprendrait rien à personne — et le hub n'en déduit
aucun état, il ne les fusionne nulle part.

### Routes — c'est par elles que l'interface agit

⚠️ **Ces deux routes sont le chemin qui fait autorité, et elles sont nommées ici
pour cette raison.** Elles ont existé deux jours, écrites et testées, sans **aucun
appelant** côté interface : le bouton « Retirer » empilait une commande
`remove_monitor` (§14), qui n'est distribuée qu'au **battement suivant**. Il
marchait donc sonde allumée et **échouait en silence sonde éteinte** —
c'est-à-dire précisément dans le cas qui motive toute la fonctionnalité. La cause
n'était pas un oubli de code : cette section décrivait le principe et l'arbitrage
**sans nommer une seule des deux routes HTTP** qui les déclenchent. Ce qui n'est
pas dans le contrat ne se branche pas.

```
POST /api/probes/{id}/monitors/remove    { "target": "8.8.8.8" }
POST /api/probes/{id}/monitors/revive    { "target": "8.8.8.8" }
     → 200 { "ok": true, "applied": true | false }
     400 cible vide  ·  403 rôle insuffisant  ·  404 sonde hors portée
```

- **Rôle `operator`**, comme tout ce qui touche une sonde : retirer ou réactiver
  une surveillance change ce qui pingue sur le réseau d'un client, ce n'est pas
  une consultation.
- **Portée de site** : une sonde hors portée rend **404** — pas `403` — et rien
  n'est écrit. « Ça existe mais pas pour vous » révèle déjà l'existence du site
  d'un autre client (§17).
- `target` est rogné de ses espaces ; vide, la route rend `400` sans rien écrire.
- Chaque appel écrit une ligne d'audit : `probe.monitor_remove`,
  `probe.monitor_revive`.

⚠️ **`applied: false` n'est pas une erreur, et ne doit pas être tu.** Il dit qu'un
changement **au moins aussi récent** avait déjà tranché pour cette cible : rien
n'a été écrit, et un écran qui afficherait quand même « retirée » affirmerait ce
que le hub vient de refuser. Rejouer le même geste à la même seconde ne réécrit
rien non plus — sans quoi un battement répété ferait avancer la date d'un état qui
n'a pas bougé.

⚠️ **Le retrait est écrit immédiatement, daté de l'horloge du hub**, sans attendre
la sonde. C'est toute la différence avec la commande : la sonde s'y aligne à son
prochain battement, qu'elle soit là ou non, et l'arbitrage « le plus récent
gagne » le fait tenir face à la liste que rapportera une machine éteinte —
antérieure par construction. Une commande, elle, ne fait rien tant que la sonde ne
revient pas, et se perd si elle ne revient jamais.

La réponse dit **« c'est écrit côté hub »**, pas « la sonde a cessé de pinguer » :
le hub ne joint jamais la sonde. L'interface doit le formuler ainsi.

⚠️ **Rien n'a été retiré au passage** : le type de commande `remove_monitor`
existe toujours et la route de commandes le sert encore. C'est le bouton qui a
changé de chemin, pour le seul qui marche que la sonde soit là ou non.

⚠️ Une sonde **inconnue** rend `404 { "error": "sonde inconnue" }` — **la même
réponse, au mot près, qu'une sonde hors portée**. C'est voulu : une sonde d'un
autre client doit rester indiscernable d'une sonde qui n'existe pas. Avant
`f8629b6`, l'absence de garde laissait la clé étrangère refuser l'écriture et la
route rendait `500 { "error": "FOREIGN KEY constraint failed" }` — un code qui
**affirme que le hub est en panne** quand la vérité est « cette sonde n'existe
pas », et qui livrait au passage le nom d'une contrainte SQL au navigateur.

### Le hub note sa décision au moment où il l'émet, ajout comme retrait

⚠️ **`POST /api/probes/{id}/commands` écrit la décision dans `probe_monitors` en
plus d'empiler l'ordre, pour `kind: "add_monitor"` comme pour
`kind: "remove_monitor"`.** L'ajout n'a pas de route dédiée et n'en a pas besoin :
il passe par la file (§14). L'asymétrie d'avant se lit dans la base de production
du 02/09 :

```
02:09:16  commande add_monitor {"ip":"8.8.8.8"}  ← émise par le hub
02:10:34  la cible est PINGUÉE, et absente de probe_monitors
02:12:31  probe_monitors reçoit enfin sa ligne
```

Trois minutes pendant lesquelles une cible réellement mesurée était **inconnue de
la liste partagée du hub — qui venait pourtant de l'ordonner**. Le hub attendait
que la sonde **réannonce** la cible pour l'inscrire. Retirer écrivait déjà tout de
suite ; ajouter attendait. C'est ce trou qui faisait porter à la cible le drapeau
« plus annoncée » sur la fiche de la sonde : il disait vrai, sur une cible que le
hub avait demandée trois minutes plus tôt.

- ⚠️ **Les deux chemins sont nécessaires, et aucun n'est retiré.** La commande
  fait **agir** la sonde ; l'écriture ne fait qu'**enregistrer la décision**.
  Noter sans empiler donnerait une cible « surveillée » que personne ne pingue —
  l'écran afficherait « en attente du premier relevé » indéfiniment.
- ⚠️ **L'écriture vient APRÈS l'empilement.** Si elle échoue, on retombe sur le
  comportement d'avant et le battement suivant inscrit la cible. Dans l'autre
  ordre, un empilement raté laisserait une ligne que rien ne viendrait confirmer.
- ⚠️ **L'arbitrage reste celui du §20** : l'ajout passe par
  `apply_monitor_change`, il ne force pas la ligne. Un retrait **plus récent**
  continue de gagner — un ajout ne ressuscite jamais une cible retirée après lui.
- **Une seule ligne d'audit**, `probe.command`, qui nomme déjà le geste et son
  auteur. Un second `probe.monitor_add` ferait lire deux gestes pour un clic.
- Sonde inconnue : `404 { "error": "sonde inconnue" }` **avant toute écriture**,
  et toujours indiscernable d'une sonde hors portée.

⚠️ **`remove_monitor` par la file de commandes fait de même**, et pour la même
raison. L'interface ne l'emprunte plus — son bouton « Retirer » passe par
`POST /monitors/remove` — mais le type de commande reste servi, et un appel
scripté rouvrait exactement la même fenêtre, en miroir. **Le défaut n'était pas
dans l'appelant, il était dans le hub qui émet un ordre sans noter sa décision** :
c'est donc là qu'il est corrigé, une fois, pour les deux gestes et pour tous les
appelants — y compris le tableau de découverte réseau, qui empile lui aussi un
`add_monitor`.

⚠️ **L'arbitrage vaut dans les deux sens.** Un retrait émis par la file **perd**
contre un ajout plus récent, exactement comme un ajout perd contre un retrait plus
récent. C'est la même règle, au même endroit — `apply_monitor_change` — et aucun
de ces deux chemins n'écrit de ligne en propre.

### ⚠️ Deux champs, deux faits — ce n'est pas une redondance

`GET /api/probes` expose les deux :

- **`monitors`** (colonne `probes.monitors`, annoncée par la sonde) dit **COMMENT** chaque
  cible se porte : `alive`, latence, disponibilité, nombre de relevés. La sonde seule mesure.
- **`probe_monitors`** (table `probe_monitors`, tenue par le hub) dit **QUI** est surveillé
  et depuis quand, avec les retraits datés que la sonde ignore encore.

Fusionner les deux ferait perdre l'un ou l'autre.

⚠️ **Une cible annoncée par la sonde mais absente de `probe_monitors` reste ACTIVE.** Une
sonde antérieure à ce mécanisme n'envoie aucun `monitor_changes` : sa table est vide alors
qu'elle pingue depuis des mois. Lire cette absence comme un retrait viderait l'onglet d'un
parc entier — le défaut du chantier, transposé dans l'interface.

**Compatibilité** : sans `monitor_changes`, le hub garde le comportement d'avant. Une sonde
non mise à jour continue de fonctionner.

## 21. Ce qui est testé, et ce qui ne l'est pas

⚠️ **Il n'y a pas de CI de test.** `.github/workflows/release.yml` est déclenché
par un tag et construit des binaires ; rien ne s'exécute sur un push. `cargo
test` comme `npm test` sont donc des gestes **manuels**, à faire avant de
déployer.

### Rust — `cargo test`

Couvre le hub et la sonde : routes, rôles, sauvegarde/restauration, conversion
Flux, construction du line protocol. C'est la partie solide.

### La doublure InfluxDB refuse un Flux invalide

Les tests du hub ne parlent pas à un vrai Influx : ils parlent à une doublure HTTP.
Elle **répondait `200` à n'importe quoi** — donc **aucun test du dépôt ne pouvait
attraper une requête malformée**. C'est ainsi qu'un `import "experimental/types"`,
paquet qui n'existe pas, a failli partir au vert : la suite entière était verte, et
c'est un influxd jetable, lancé à la main, qui l'a arrêté.

Elle lit désormais le Flux avant de répondre, et refuse en `400` :

- un `import` **absent de la liste des paquets constatés valides** sur influxd
  2.9.1 ;
- un `aggregateWindow` sans `every`, ou avec un `fn:` inconnu ;
- un `range(...)` **vide par construction** — bornes inversées, ou durée positive
  sans `stop`, c'est-à-dire une fenêtre qui vise le futur.

⚠️ **Ce n'est pas un moteur Flux, et ça ne doit jamais le devenir.** Une doublure
qui simule tout devient un second logiciel à maintenir, qui finit par diverger
d'Influx et par produire de **faux échecs** — pires que les faux succès qu'on
corrige, parce qu'ils font perdre confiance dans la suite entière. Elle ne refuse
donc que ce qu'un vrai influxd refuse de façon **certaine**, constaté en le lui
soumettant, et laisse passer tout le reste.

⚠️ Conséquence directe : un paquet absent de la liste est refusé **non parce
qu'Influx le refuserait**, mais parce que **personne ne l'a vérifié**. Pour en
ajouter un : le soumettre à un influxd réel, constater le `200`, puis l'inscrire.

Deux niveaux de test, et il faut les deux : le **verdict** (la fonction de refus,
testée seule) et le **câblage** (un appel HTTP réel à la doublure). Sans le second,
la fonction pourrait être parfaite et n'être appelée nulle part.

Au passage, le hub **remonte la cause** d'un refus d'Influx au lieu de la jeter :
Influx explique toujours ses refus (« invalid import path… », « cannot query an
empty range »), et on n'en gardait qu'un « 400 Bad Request » muet. L'opérateur —
et le test en échec — n'avaient plus rien pour comprendre.

### Interface — `npm test`

`svelte-check` puis Vitest (`web-ui/vitest.config.ts`), sur les fonctions pures
de `web-ui/src/lib` : `metrics.ts`, `charts.ts`, `format.ts`.

Ces tests existent pour une raison datée. Le 29/08/2026, **trois défauts
d'affichage** ont atteint la production alors que le backend rendait la bonne
réponse et que tous les tests Rust passaient :

1. Les en-têtes de colonnes de la vue de parc avaient disparu — en déplaçant
   les règles `.cols`, leurs enveloppes `@media` avaient été perdues, et
   l'en-tête affichait cinq colonnes quand les lignes en avaient sept.
2. Les trois graphiques d'une sonde restaient vides malgré des milliers de
   points en base : le hub décore le libellé d'une courbe de ses étiquettes
   (`latency_ms · 10.0.30.12`) et l'interface cherchait `latency_ms`.
3. Le second moteur de speedtest n'était jamais tracé — un `.find` là où il
   fallait un `.filter`.

Aucun n'était visible côté Rust. **Ce qui casse à cette frontière, c'est la
lecture de la réponse, pas sa production** — d'où des tests sur des fonctions
pures plutôt que sur des composants montés : un test de fonction pure ne dérive
pas avec le rendu, et ces trois défauts y étaient tous attrapables.

Le CSS, lui, reste hors de portée d'un test unitaire. Le défaut n°1 se serait
vu à l'œil, pas dans une assertion : une capture avant/après reste nécessaire
pour toute modification de mise en page.

### Le périmètre de compilation — `cargo check --workspace`

🔴 **`cargo-lowmem check --workspace --all-targets` fait partie des gestes
manuels d'avant-livraison, au même titre que `cargo test` et `npm test`.**

Il existe pour une raison datée. Le 02/09/2026, la publication a échoué **sur
les trois plateformes** sur une erreur de compilation triviale : `ec83f01`
avait changé `PingSample.alive` en `Option<bool>` dans `lanprobe-core`, et le
site d'appel de `src-tauri` n'avait pas suivi. Personne ne l'a vue parce que
les suites étaient lancées en `-p lanprobe-core -p lanprobe-server -p
lanprobe-web` : **le crate de l'application de bureau n'était dans aucun `-p`**,
et rien ne le compilait donc jamais. Il contenait pourtant déjà des tests
(`src-tauri/src/updater.rs`) que personne n'exécutait.

⚠️ **Le trou n'était pas dans la finesse des tests, il était dans le périmètre
de compilation.** Aucun test supplémentaire n'aurait attrapé cette erreur : un
test ne s'exécute que sur du code compilé, et ce code ne l'était pas. Une suite
ciblée laisse des crates entiers hors du champ, et c'est ce qui a laissé une
erreur de compilation aller jusqu'à la publication.

⚠️ `--all-targets` n'est pas facultatif : sans lui, les `#[cfg(test)]` restent
hors du champ, et un test qui ne compile plus passe inaperçu jusqu'au jour où
on le lance.

⚠️ Ce dépôt **n'a aucune CI de test** (cf. le début de cette section) : le tag
déclenche une construction, qui est le premier moment où le crate de bureau est
compilé. Sans ce geste manuel, la première machine à découvrir qu'un crate ne
compile plus est celle qui produit les binaires livrés.

### Le contexte de build de l'image — `docker build --target rust-builder`

🔴 **Avant toute release du hub : `docker build --target rust-builder -t
lp-check .`**, puis `docker rmi lp-check` (et `docker builder prune -f` si le
disque manque).

Il existe pour une raison datée. Le 03/09/2026, la construction de l'image
`hub-1.6.0` a échoué sur trois `include_str!` : `report_i18n.rs` embarque les
catalogues du navigateur (`web-ui/src/lib/i18n/*.json`) pour qu'un renommage de
clé casse la compilation plutôt que de laisser diverger les libellés du
classeur et ceux de l'interface. Or l'étape `rust-builder` ne copiait que
`Cargo.toml`, `Cargo.lock`, `crates`, `src-tauri` et `web-ui/dist` — **jamais
les sources de `web-ui`**. Les fichiers n'existaient donc pas dans le contexte.

⚠️ **La compilation locale ne pouvait pas voir ce défaut, et elle n'a pas
menti** : sur la machine, le dépôt entier est présent, donc `include_str!`
trouve ses fichiers. **Le défaut n'était pas dans le code, il était dans le
contexte de build de l'image** — un ensemble de fichiers strictement plus petit
que le dépôt, que seul un `docker build` reproduit. C'est la même leçon que
`--all-targets` la veille : le trou est dans le périmètre de vérification, pas
dans la finesse des tests.

⚠️ `--target rust-builder` et pas l'image entière : c'est l'étape qui compile,
elle s'arrête avant le téléchargement d'InfluxDB, et elle attrape tout ce qui
manque au contexte. Sur la machine à 3,8 Go, la lancer **seule** — c'est une
compilation Rust en `--release`.

## 22. Appairage d'un appareil

Demandé pour l'app iOS. L'exigence est une phrase, et elle commande tout le
reste : « je ne veux pas devoir taper mon mot de passe ou me ré-enrôler en haut
d'une échelle, donc tant que l'app n'est pas révoquée côté hub, elle doit
toujours arriver à se reconnecter ».

🔴 **Lue littéralement, cette phrase interdit la session.** Une session est un
objet qui expire — c'est sa définition. Tant que l'app s'authentifie par une
session, il existe un instant où elle redemande le mot de passe, et cet instant
tombe un jour en haut d'une échelle, parce que c'est là qu'on ouvre l'app.

### Trois objets, trois durées de vie

| Objet | Vit où | Durée | Ce qui le tue |
|---|---|---|---|
| **Identité d'appareil** — `device_id` + secret | trousseau du téléphone · ligne `paired_devices` en SQLite | illimitée | une révocation explicite, et rien d'autre |
| **Jeton d'accès** | mémoire vive de l'app, jamais écrit sur le disque du téléphone | 15 min | le temps — sans conséquence : il se renouvelle en silence |
| **Session web** (cookie) | navigateur | inchangée | ne concerne pas l'app : les deux chemins coexistent |

Pourquoi deux jetons plutôt qu'un secret durable présenté à chaque requête : un
secret durable qui accompagne chaque requête finit dans le journal d'un reverse
proxy mal configuré, mille fois par jour. Avec le renouvellement, il ne quitte le
trousseau qu'une fois par quart d'heure. C'est le seul argument, et il suffit.

### Le code d'appairage

8 caractères, 15 minutes, **usage unique** — mêmes règles que le code
d'enrôlement d'une sonde (§3), et pour les mêmes raisons. Le hub web l'affiche en
QR **et** en clair, avec son compte à rebours : un code dont on ne voit pas
l'expiration se réessaie trois fois avant qu'on comprenne, et la saisie manuelle
est le chemin de secours obligatoire — la caméra échoue, et le hub web est
parfois ouvert sur le téléphone lui-même, auquel cas il n'y a aucun second écran
à photographier.

🔴 **Quatre raccourcis à refuser**, tous déjà tranchés pour les sondes :

1. mettre le **mot de passe du compte** dans le QR — un mot de passe affiché à
   l'écran, photographiable, qui ne se révoque pas appareil par appareil ;
2. y mettre un **jeton de longue durée** — une image devient un identifiant
   permanent ;
3. rendre le code **réutilisable** « pour appairer la tablette aussi » : on en
   émet un second, c'est gratuit ;
4. le faire durer **24 h** « pour être tranquille ». Le confort d'une fois par
   appareil ne paie pas une fenêtre d'attaque d'une journée.

🔴 **Un seul code valide par compte** (audit RSSI, F4) : en émettre un date les
précédents encore ouverts (`pair_codes.superseded_at`, v32), qui ne s'utilisent
plus. Le code se retrouve par `code_lookup` (SHA-256, indexé) et ne coûte qu'une
vérification argon2, hors du verrou de la base — il en coûtait une par code
vivant, verrou tenu. `POST /api/pair` est limité à 10 échecs en 5 min par
adresse (`429`).

⚠️ **Un code est émis depuis une session authentifiée, pour son propre compte.**
Il ne crée aucun compte et n'élève aucun droit : l'appareil hérite du rôle et de
la portée de site de celui qui l'a émis, **jamais plus**. Un code volé chez un
`viewer` ne donne qu'un `viewer`.

### Table `paired_devices` — calquée sur `probes`, délibérément

```sql
CREATE TABLE paired_devices (
  device_id    TEXT PRIMARY KEY,               -- UUIDv4
  username     TEXT NOT NULL REFERENCES users(username),
  name         TEXT NOT NULL,                  -- « iPhone 15 — Benjamin »
  secret_hash  TEXT NOT NULL,                  -- argon2id : jamais le secret en clair
  platform     TEXT,                           -- « iOS 18.2 · iPhone 15 »
  app_version  TEXT,
  created_at   INTEGER NOT NULL,
  last_seen    INTEGER,
  last_ip      TEXT,
  revoked_at   INTEGER
);
```

La même forme que `probes` : condensat argon2id du secret, `last_seen`,
`revoked_at`, **aucune suppression**. Un appareil est à un compte ce qu'une sonde
est à un site — le hub n'a donc aucun motif nouveau à inventer.

⚠️ **La clé du propriétaire est `username`, pas `id`.** C'est la colonne que
`user_sites` référence déjà (§17), celle que le journal d'audit inscrit, et celle
que `identity_of` relit à chaque requête. Passer par l'entier aurait donné deux
manières de désigner le même compte dans le même schéma, et une jointure de plus
à chaque renouvellement de jeton.

### Routes

| Route | Auth | Rôle | Note |
|---|---|---|---|
| `POST /api/me/pair-codes` | session **web uniquement** | `viewer` | calque de `/api/enroll-codes`. Chacun agit sur **son** compte (§19). 🔴 `403` avec un jeton d'appareil (§ 27, A3). Un seul code valide par compte |
| `POST /api/pair` — `{ code, name, platform, app_version }` | le **code** | — | → `201 { device_id, device_secret, user, role, scope }`. Le secret n'est rendu **qu'ici, une fois** |
| `POST /api/devices/token` | `Bearer <device_secret>` | — | → `200 { access_token, expires_in: 900 }` |
| `GET /api/me/devices[?archived=true]` · `PATCH /api/me/devices/{id}` · `POST /api/me/devices/{id}/revoke` · `POST /api/me/devices/{id}/archive` | session | `viewer` | **les siens**. Ouvert à `viewer` : celui qui perd son téléphone à 22 h doit pouvoir le révoquer seul. 🔴 Compte démo : **l'appareil appelant seul** (§ 27) |
| `GET /api/devices[?user=][&archived=true]` · `POST /api/devices/{id}/revoke` · `POST /api/devices/{id}/rotate` · `POST /api/devices/{id}/archive` | session | `admin` | ceux de **tous** les comptes : un opérateur parti de l'entreprise ne se révoque pas lui-même |

### Ce que le QR transporte

```
lanprobe://pair?hub=<url du hub>&code=<XXXX-XXXX>&fp=<empreinte SHA-256>
```

`hub` est le réglage `hub_public_url` quand il est posé — c'est déjà l'adresse
que reçoivent les sondes — sinon l'en-tête `Host` de la requête : celui qui
affiche le QR est sur la page du hub, l'adresse de sa barre d'URL est donc celle
qui marche depuis son réseau. 🔴 Dans ce second cas, le schéma suit
`X-Forwarded-Proto` **quand la requête vient d'un proxy de `trusted_proxies`**
(§ 27, A5) — sinon un hub en clair derrière un proxy TLS annonçait `http://`.
La réponse de `POST /api/me/pair-codes` rend aussi `hub`, l'adresse annoncée.

🔴 **`fp` est absent quand le hub sert en clair**, et son absence est une
information : le téléphone n'a alors rien à épingler, parce que le certificat
qu'il verra est celui du reverse proxy. Un champ vide le ferait comparer à du
néant.

🔴 **Et absent aussi quand le hub fait son TLS mais qu'un proxy le termine
devant lui** (§ 27, C1) — dans le QR comme dans `cert_fingerprint` de la
réponse de `POST /api/pair`. L'empreinte n'est annoncée que si la requête ne
vient pas d'un proxy de confiance **et** que `hub_public_url` est absente ou
désigne l'adresse même par laquelle on parle au hub (`Host`). L'app épinglait
sinon le certificat interne et échouait ensuite en `certificateMismatch` sur
chaque requête.

⚠️ **Ni mot de passe, ni jeton de longue durée dans le QR** — les deux premiers
raccourcis refusés ci-dessus. L'image ne porte qu'un code de quinze minutes à
usage unique ; photographiée, elle ne vaut plus rien passé ce délai.

`POST /api/devices/token` attend le `device_id` dans le **corps** et le secret en
`Authorization: Bearer`. Le secret seul ne désignerait aucune ligne : il est
haché en base, il ne s'indexe pas.

⚠️ **`POST /api/devices/token` vit hors de `/api/me/*`** : ce n'est pas une
session qui l'authentifie. La ranger dans `/api/me/*` l'aurait mise derrière la
garde de session, c'est-à-dire derrière ce qu'elle existe précisément pour
remplacer. Même raison que les quatre routes à jeton de sonde (§17).

**Aucune route ne supprime un appareil**, comme aucune ne supprime un compte ni
une sonde. On révoque : la ligne reste, parce que le journal d'audit la nomme, et
une ligne d'audit qui pointe une cible disparue ne prouve rien.

### Un appareil révoqué se MASQUE — il ne se supprime pas

Un appareil révoqué encombrait une liste qu'on relit pour y chercher un intrus.
`POST /api/{me/,}devices/{id}/archive` avec `{ "archived": true }` le sort de la
liste ; `GET …/devices?archived=true` le ramène. Même colonne, même mot et même
forme que l'archivage d'un site (§17) : inventer un troisième vocabulaire pour
le même geste aurait donné deux manières de ranger dans le même produit.

🔴 **Pourquoi masquer et non supprimer — la vérification faite avant d'écrire.**
La ligne porte de l'information qu'**aucun journal ne garde** :

| Information | Où elle vit | Dans l'audit ? |
|---|---|---|
| `device_id` ↔ `name` | la ligne | **non** — `device.pair` inscrit le *nom*, `device.revoke` l'*identifiant*, rien ne les rejoint |
| `last_seen`, `last_ip` | la ligne | **non** — et c'est le seul détecteur d'un secret copié, le secret ne tournant pas à l'usage |
| `platform`, `app_version` | la ligne | non |

Supprimer la ligne rendrait donc illisible chaque ligne d'audit qui la vise :
`device.revoke` sur `0c1e…` ne se rattacherait plus à aucun téléphone.

🔴 **Seul un appareil DÉJÀ RÉVOQUÉ peut être masqué**, et le refus est dans la
couche de stockage, pas seulement à l'écran — la route s'appelle à la main.
Masquer un appareil actif le sortirait de la seule liste où l'on peut
s'apercevoir qu'un téléphone perdu s'en sert encore, **sans rien lui retirer** :
son identité n'expire pas. Ce serait l'exact inverse du but de cet écran.

⚠️ **Le compteur de la section ne compte que ce qu'il montre.** Annoncer
« 2 appareils » en cachant trois révoqués serait un mensonge tranquille. Les
nombres affichés sont ceux des lignes rendues : ouvrir la bascule les fait
monter, et c'est cohérent avec ce qu'on a sous les yeux.

### Ce qui ne coupe PAS l'accès

| Événement | Pourquoi il ne change rien |
|---|---|
| Le jeton d'accès expire | renouvelé sans écran ni saisie. Cas nominal, quatre-vingt-seize fois par jour |
| **Changement de mot de passe** | le mot de passe n'authentifie pas l'appareil |
| Redémarrage du hub | la ligne `paired_devices` est en base, pas en mémoire |
| Trois semaines sans réseau | **aucune** règle « non vu depuis N jours = révoqué » |
| Mise à jour de l'app | le trousseau y survit |
| Rétrogradation du compte | l'accès tient, ce qu'il permet rétrécit |

⚠️ **Le point contre-intuitif, et il exige une phrase à l'écran.** Sur le web,
changer son mot de passe est le geste réflexe de « j'ai perdu mon téléphone ».
Ici, il ne fait rien. L'écran de changement de mot de passe du hub doit donc
porter : « cela ne déconnecte aucun appareil appairé — voir Appareils ». Sans
elle, on fabrique quelqu'un qui se croit protégé et ne l'est pas.

⚠️ **Pas de révocation par inactivité.** Une révocation « non vu depuis 90 jours »
est une expiration déguisée qui se déclenche au retour de congés. Le hub affiche
« vu il y a 41 j » et laisse un humain décider.

⚠️ **Un appareil n'a pas de rôle propre** : il hérite du rôle et de la portée de
site **courants** de son propriétaire, relus à chaque requête comme pour une
session (§11). Jamais d'une copie figée à l'appairage — une portée gelée dans un
jeton survivrait à sa révocation.

### Ce qui coupe l'accès — trois actes explicites

1. **Révoquer l'appareil.** Audit : `device.revoke`.
2. **Désactiver le compte propriétaire.** Ses appareils tombent avec lui : le
   §11 pose déjà la règle pour les sessions, et un appareil qui y survivrait
   serait un trou dans la seule procédure de départ d'un salarié.
3. **Restaurer une sauvegarde antérieure à l'appairage.** Ce n'est pas une
   révocation, mais ça y ressemble — d'où le motif `unknown` ci-dessous.

### 🔴 Le secret d'appareil NE TOURNE PAS à l'usage

Le réflexe du métier est la *refresh token rotation* : faire tourner le secret
durable à chaque renouvellement, ce qui détecte un secret copié par rejeu. **Ici
c'est le mauvais choix, et il produit précisément la panne interdite.**

Faire tourner, c'est écrire le nouveau secret des deux côtés. Si la réponse se
perd — une 4G qui coupe entre l'écriture du hub et la réception du téléphone — le
téléphone garde un secret mort et le hub un secret jamais arrivé. L'app doit se
réappairer. Et ce scénario ne se déclenche pas au hasard : il se déclenche là où
le réseau est mauvais, c'est-à-dire **là où le technicien travaille**.

Retenu : le secret tourne sur un **geste explicite** depuis le hub
(`POST /api/devices/{id}/rotate`), et le mot est celui du produit — *faire
tourner*, comme `probe.rotate` (§9).

Ce qu'on perd : la détection automatique d'un secret copié. Il n'y a plus de
rejeu à repérer. Le seul détecteur restant est **humain** — la dernière vue et la
dernière adresse dans l'écran Appareils. C'est le prix, payé sciemment, et c'est
ce qui rend cet écran obligatoire plutôt que confortable.

Variante gardée en réserve, si un audit l'exige : rotation **avec recouvrement**
— l'ancien secret reste valable jusqu'à ce que le nouveau serve une fois. Elle
règle la réponse perdue, coûte deux secrets à tenir de chaque côté, pour un gain
que l'écran Appareils couvre déjà. Écartée en v1, pas condamnée.

### ⚠️ « Session expirée » est le mot à ne plus employer

`POST /api/devices/token` rend `401` **avec un motif**, parce que les trois causes
appellent trois conduites différentes :

| `reason` | Ce que l'app affiche | Ce que la personne fait |
|---|---|---|
| `revoked` | « Cet appareil a été révoqué depuis le hub. » | elle appelle celui qui l'a révoqué — réappairer serait un contournement |
| `unknown` | « Ce hub ne connaît pas cet appareil — il a peut-être été restauré depuis une sauvegarde antérieure à l'appairage. » | elle réappaire, légitimement |
| `account_disabled` | « Le compte `benjamin` a été désactivé. » | rien de ce qu'elle fera sur ce téléphone n'y changera quelque chose |

⚠️ **Les routes protégées, elles, ne nomment aucun motif** : elles répondent
`401 { error: "authentification requise" }`, et l'app renouvelle son jeton — c'est
`POST /api/devices/token` qui lui dira quoi faire. Le dire sur chaque route
apprendrait à qui présente un jeton quelconque quels appareils existent.

🔴 **Cette asymétrie est voulue, et il ne faut pas l'uniformiser.** Le motif est
explicite là où il change la conduite de la personne, muet là où il n'y a rien à
distinguer. Mais le refus générique ne dit pas non plus « session expirée » : le
mot serait faux — rien n'expire dans ce modèle — et il ferait attendre au
technicien une reconnexion qui n'arrivera pas. « Authentification requise » est
vrai du cookie absent comme du porteur invalide, et n'en révèle pas un mot de
plus.

⚠️ **Un refus définitif arrête l'app** : elle va à l'écran d'appairage et s'y
tient. Une erreur **réseau**, elle, se réessaie avec un délai croissant — c'est
l'inverse. Sans cette distinction, un téléphone révoqué inonderait le journal
d'audit, qui est en ajout seul et sans purge.

## 23. Rapports produits par le hub

Jusqu'ici le classeur SLA était fabriqué **dans le navigateur**
(`web-ui/src/lib/sla-report.ts`, `exceljs` + `<canvas>`). Une app native n'a ni
l'un ni l'autre. Le hub produit donc le fichier, et **le même** : pas un
équivalent, pas une version mobile allégée. Un seul générateur, un seul document
— sans quoi on ne passe pas de deux générateurs à un, on passe à trois.

### 🔴 Un rapport gardé n'est pas un fichier, c'est une trace

Tant que le classeur naissait dans le navigateur, il n'existait nulle part : un
`Blob` en mémoire, remis au navigateur, et rien ne restait. Personne ne savait
qui l'avait sorti. Dès qu'il est produit par le hub et gardé pour être
retéléchargé, il devient **une extraction de données d'un client, faite par
quelqu'un, à une date**.

⚠️ **Et la purge efface la traçabilité si l'on ne sépare pas deux objets.**
Purger « les rapports » du dimanche emporterait la réponse à « qui a extrait les
données de Durand le 12 août ».

| | Le fichier | L'entrée |
|---|---|---|
| Quoi | le `.xlsx` | qui, depuis quel appareil, quel client, quelle fenêtre, quelles sondes, quand |
| Où | `<config-dir>/reports/` | table `reports` et journal d'audit |
| Poids | des centaines de ko | des dizaines d'octets |
| Durée | purgé au délai réglé (`report_days`, §7) | **jamais purgée** |

C'est la distinction que le §11 pose déjà pour ses deux journaux. Ici, deux
registres : celui qui sert à travailler, celui qui sert à rendre des comptes.

### Table `reports` — deux durées de vie dans une seule table

```sql
CREATE TABLE reports (
  report_id    TEXT PRIMARY KEY,              -- UUIDv4, non devinable : il sert d'URL
  site_id      TEXT NOT NULL REFERENCES sites(site_id),
  requested_by TEXT NOT NULL REFERENCES users(username),
  device_id    TEXT REFERENCES paired_devices(device_id),  -- NULL = demandé depuis le hub web
  probe_ids    TEXT NOT NULL,                 -- JSON : les sondes retenues
  locale       TEXT NOT NULL,                 -- la langue du SITE, résolue au moment de la demande
  range_start  INTEGER NOT NULL,
  range_stop   INTEGER NOT NULL,
  state        TEXT NOT NULL,                 -- preparing | ready | failed | purged
  step         TEXT,                          -- « sonde 2 sur 3 — Lyon »
  error        TEXT,                          -- la cause NOMMÉE, jamais « erreur »
  file_name    TEXT,
  file_size    INTEGER,
  file_sha256  TEXT,
  requested_at INTEGER NOT NULL,
  ready_at     INTEGER,
  expires_at   INTEGER,
  purged_at    INTEGER,
  downloads    INTEGER NOT NULL DEFAULT 0
);
```

🔴 **La ligne n'est JAMAIS supprimée.** La purge remplit `purged_at`, vide
`file_name` / `file_size` / `file_sha256` et met `state = 'purged'`. Un rapport
purgé reste visible dans la liste, à sa date, avec son demandeur — il n'est
simplement plus téléchargeable. C'est ce qui fait tenir « savoir qui a demandé »
en présence de la purge.

⚠️ **`device_id` n'est pas du zèle.** « Qui a demandé » désigne une personne ; si
un téléphone est perdu et que celui qui le tient sort trois rapports clients,
l'audit dira « benjamin » — ce qui est vrai et trompeur. L'appareil restreint la
réponse. `NULL` veut dire « depuis le hub web », pas « inconnu ».

⚠️ **`locale` est écrite dans la ligne, pas relue à la génération.** La langue est
celle du SITE **au moment de la demande** (voir plus bas) ; la relire au moment
de produire donnerait un classeur dans la langue réglée cinq minutes plus tard,
et une régénération ne rendrait plus le même document.

### Les quatre routes

```
POST /api/sites/{id}/reports   { probe_ids?: [...], range | start/stop }
                               → 202 { report_id, state: "preparing" }
                               → 429 { error, retry_after } + Retry-After si le
                                 compte a déjà un rapport en préparation (< 1 h)
                                 ou 20 demandes dans l'heure (§ 27, F6)
GET  /api/sites/{id}/reports   l'historique du site
GET  /api/reports/{id}         le suivi — state, step, error, file_size, expires_at
GET  /api/reports/{id}/file    le fichier : Content-Length garanti + empreinte
                               410 Gone si purgé
```

⚠️ **Un site, une fenêtre, un sous-ensemble de ses sondes.** Le générateur lit le
site et la fenêtre du **premier** relevé et suppose qu'ils valent pour tous : il
ne sait pas produire un classeur à deux sites ni à deux périodes. C'est déjà vrai
par construction dans l'interface — on ne peut pas cocher des sondes de sites
différents — et ça se traduit ici directement en contrat de route. `probe_ids`
absent = **toutes les sondes du site dans la portée de l'appelant**, jamais
toutes celles du site.

⚠️ **L'historique est une route DE SITE (`GET /api/sites/{id}/reports`), pas une
liste globale filtrée par un paramètre.** Un `GET /api/reports?site=` aurait
obligé le handler à vérifier lui-même sa portée — la forme dont le §17 dit
qu'elle finit par être oubliée. Ici le site est dans le chemin, donc la garde de
portée s'applique **avant** le handler, sans que personne ait à y penser. Un
compte restreint à Durand ne voit pas qu'un rapport Martin existe : le nom d'un
client est déjà une information.

⚠️ **`GET /api/reports/{id}` et `/file` portent un `report_id`, pas un
`site_id`** : leur portée se vérifie sur le site **du rapport**, dans le handler.
Un rapport hors portée rend `404` — même code, même message que partout ailleurs.

**Aucune route ne supprime un rapport**, et l'app n'a pas de bouton
« supprimer ». Un fichier s'en va par la purge, à sa date annoncée. Qui peut
effacer un rapport peut effacer la trace de son extraction — la raison même qui
interdit de nettoyer le journal d'audit.

### 🔴 Un fichier tronqué s'ouvre très bien

Sur un chantier, un téléchargement s'interrompt. Un CSV coupé en deux se lit sans
erreur, avec moins de lignes. Un XLSX tronqué échoue *généralement* à l'ouverture
— mais « généralement » n'est pas une garantie. Un rapport incomplet remis à un
client est très exactement la valeur plausible et fausse que ce produit refuse, à
l'endroit où elle coûte le plus cher.

**Règle : un téléchargement à moitié réussi se solde par un échec visible, jamais
par un fichier disponible.** Ce qui la garantit, côté hub :

- **`Content-Length` sur une réponse non *chunkée*.** ⚠️ Une réponse construite en
  flux part volontiers en `Transfer-Encoding: chunked`, auquel cas il n'y a
  **aucune taille à comparer** et la garantie tombe en silence. Le corps est donc
  servi d'un bloc, avec sa longueur annoncée.
- **Une empreinte du corps** — `X-LanProbe-Sha256`, la même que `file_sha256`.
  C'est le seul contrôle qui attrape aussi une **corruption silencieuse**, pas
  seulement une coupure.
- Le message d'échec côté app dit **les deux nombres** : « attendu 248 013 o ·
  reçu 91 220 o ». Un « erreur réseau » générique ne permet pas de décider s'il
  faut réessayer ou appeler.

⚠️ **Un fichier purgé rend `410`, pas `404`.**
`410 { "state": "purged", "purged_at": … }` dit « il a existé, il n'est plus
là » — ce que l'entrée dit aussi. `404` dirait « ça n'a jamais existé », et l'app
afficherait un rapport dont elle vient d'afficher la ligne. L'écran propose alors
*Redemander*. Jamais un fichier de zéro octet, jamais un classeur partiel. Le
retéléchargement subit **exactement** les mêmes contrôles que le premier.

### 🔴 La langue du rapport est celle du SITE, pas celle de l'opérateur

**Décision révisée.** Le classeur part chez **un client** : sa langue est une
propriété du client, pas de l'employé qui appuie sur le bouton. C'est ce qui
garantit qu'un même client reçoive **toujours** ses rapports dans la même
langue, quel que soit l'opérateur — sans quoi deux techniciens du même hub lui
envoyaient deux documents différents, et personne ne s'en apercevait avant lui.

Le générateur lit `sites.report_locale` (§ 4) et fige le résultat dans
`reports.locale`. Un site sans langue choisie garde le défaut du hub, `fr`.

⚠️ **Le champ `locale` du corps n'est plus écouté.** Il reste **accepté sur le
fil** — l'app iOS l'envoie en dur et une app déjà installée doit continuer
d'obtenir ses rapports plutôt qu'un `400` —, mais il ne décide plus rien. Le hub
web a cessé de l'envoyer : un champ qui ne fait rien finit par être cru.

⚠️ **Ne pas confondre avec `users.ui_locale`**, la langue de l'INTERFACE. Ce
sont deux questions ; les confondre était le défaut. L'argument qui tenait ici —
« l'opérateur relit le document avant de l'envoyer, il ne peut relire que ce
qu'il lit » — décrit une **relecture**, pas le destinataire ; il ne justifie pas
d'imposer au client la langue de qui a cliqué.

⚠️ **Écart connu** : le générateur de repli du navigateur
(`web-ui/src/lib/sla-report.ts`, employé quand le hub est plus ancien que la
route `/reports`) rédige toujours dans la langue de l'interface — ses appelants
lui passent `$_`. Il faudrait y charger le catalogue du site pour l'aligner.

### La purge

- Sur les fichiers dont `expires_at` est passé, avec
  `expires_at = ready_at + report_days` (§7).
- ⚠️ **`expires_at` est fixé à la préparation et ne bouge plus**, même si le
  réglage change ensuite. L'app a affiché « disponible jusqu'à demain 9:44 » : un
  réglage raccourci ne doit pas faire disparaître le fichier plus tôt que ce qui
  a été annoncé. **Une date annoncée est tenue.** Le nouveau réglage vaut pour
  les rapports suivants.
- Un rapport **en préparation** n'est jamais purgé : il n'a pas encore de date de
  fin.
- ⚠️ **Au démarrage, le hub clôt en échec ce qui était « en préparation ».** Sans
  ça, un redémarrage laisse une demande éternellement en cours et l'app affiche
  une progression qui n'avance plus — une valeur plausible et fausse. Cause
  nommée : « le hub a redémarré pendant la préparation ». **Rien ne reprend tout
  seul** : une préparation reprise à moitié produirait un classeur partiel.

### Les deux lignes d'audit, et ce qu'elles peuvent honnêtement affirmer

| Action | Écrite quand | Pourquoi séparée |
|---|---|---|
| `report.request` | à la demande, puis une **seconde** ligne au verdict (`success`/`failure`, cause dans `detail`) | `detail` porte le périmètre : site, fenêtre, nombre de sondes |
| `report.download` | à **chaque** envoi du fichier | demander et télécharger ne sont pas le même acte, ni forcément la même personne. Claire prépare lundi, Benjamin retélécharge jeudi |

⚠️ **Le hub sait qu'il a servi le fichier ; il ne sait pas que le téléphone l'a
reçu.** Une connexion qui meurt à 80 % laisse une réponse commencée côté serveur
et rien d'exploitable côté client. Le libellé est donc « le hub a servi le fichier
à X », pas « X a téléchargé ». Un journal qui affirme plus que ce qu'il observe
est un journal sur lequel on s'appuiera un jour à tort.

⚠️ **Pourquoi l'audit ne peut pas tenir lieu de liste**, et donc pourquoi la table
`reports` existe : `GET /api/audit` est `admin`, alors que le technicien qui
retélécharge est `operator` — lui ouvrir l'audit lui donnerait toutes les
connexions et toutes les révocations du hub pour retrouver un fichier. Et l'audit
est sans état : il ne sait dire ni « prêt » ni « purgé », ni où est le fichier, ni
sa taille, ni son empreinte — les cinq choses dont l'écran a besoin.

### Écarté : dédoublonner deux demandes identiques

Tentant — deux techniciens sur le même site le même jour font tourner deux fois
trente requêtes Flux. Écarté en v1 : la règle d'équivalence (même site, mêmes
sondes, même fenêtre — à quelle granularité ?) est plus coûteuse à définir juste
qu'à recalculer, et un faux « c'est le même rapport » remettrait le fichier
d'hier en le présentant comme celui d'aujourd'hui. C'est la valeur plausible et
fausse, sur le document qui part chez le client.


## 24. Paquets de la sonde, servis par le hub

Le besoin naît à l'enrôlement : le hub donne un code, et il fallait aller
chercher le binaire ailleurs. **C'est à cet endroit précis que le lien
manquait** — pas dans les réglages.

Un seul bouton, qui ouvre une liste. Quatre boutons noieraient le geste
principal de cet écran, qui reste l'enrôlement.

### Le hub relaie, il ne pointe pas

1. **Le poste du client n'a plus besoin d'atteindre GitHub** — seul le hub sort.
   Sur un réseau d'entreprise filtré, c'est la différence entre « ça marche » et
   « débrouillez-vous ».
2. 🔴 **Le hub vérifie la signature minisign avant de servir.** Même mécanisme
   et même clé que l'updater embarqué dans l'app. C'est le point qui justifie
   toute la fonctionnalité, pas une option : un hub qui distribue des binaires
   non vérifiés depuis son propre serveur est **moins** sûr que le lien GitHub
   qu'il remplace, parce que la personne ne voit même plus d'où ils viennent.

⚠️ **Récupération à la demande, jamais au démarrage.** Tirer cinquante
mégaoctets sur chaque hub pour des paquets que personne ne demandera peut-être
est un coût pour rien.

⚠️ **L'écran d'enrôlement ne dépend d'aucun appel sortant.** Ces routes sont les
seules à sortir, et seulement quand on ouvre la liste. Un hub sans Internet
affiche son code d'enrôlement comme d'habitude ; l'indisponibilité des paquets
**se dit**, elle ne se devine pas devant un bouton mort.

### Ce qui est distribuable, et ce qui ne l'est pas

| Plateforme | Fichier | Signé par la CI |
|---|---|---|
| `macos` | `lanprobe_vX.Y.Z_universal.pkg` | oui |
| `windows` | `lanprobe_vX.Y.Z_x64-setup.exe` | oui |
| `debian` | `lanprobe_vX.Y.Z_amd64.deb` | oui |
| `debian-headless` | `lanprobe-server_vX.Y.Z_amd64.deb` | oui — **à partir de la première release suivant le 03/09/2026** |

🔴 **Le `.dmg` n'est pas distribué** : la CI ne le signe pas (elle publie un
`.sha256` à côté, sur la même release — une empreinte publiée au même endroit
que le fichier ne prouve rien contre une release compromise). Le `.pkg`, lui,
est signé, notarisé et stapled : c'est celui que le hub sert.

🔴 **Le `.deb` headless n'était pas signé** : son job de CI ne comportait pas
d'étape de signature, contrairement aux trois autres, et personne ne l'avait vu
avant que le hub ne s'en plaigne. L'étape est ajoutée
(`.github/workflows/release.yml`, job `build-linux-server`).

⚠️ **La correction ne vaut que pour les versions à venir** — les releases déjà
publiées n'ont pas de `.sig` pour ce paquet, et on n'y touche pas. L'écran reste
donc vrai pour elles : la ligne dit « non signé », **n'offre aucun bouton**, et
renvoie vers la page de la version. Un état « non signé » n'existe que si le hub
a lu la release : il y a donc toujours une page vers laquelle renvoyer.

🔴 **Tout paquet ajouté à la release doit être signé**, sans quoi il sera publié
mais indistribuable par les hubs. Le commentaire du job le dit en toutes lettres,
à l'endroit où quelqu'un ajoutera le quatrième.

### Le cache

Sur le volume, à côté des rapports : `packages/<tag>/<nom d'asset>`. Un
téléchargement en cours porte le suffixe `.part` et **n'est jamais servi** — un
installeur tronqué s'ouvre, et échoue beaucoup plus loin, sur la machine du
client. Le fichier n'est renommé qu'**après** vérification de sa signature.

⚠️ **La purge compte des versions, pas des jours** (`package_keep_versions`,
défaut 2, plancher 1). « Ce qui date de plus de N jours » purgerait le paquet de
la version courante sur un hub tranquille, pour le faire retélécharger au
prochain enrôlement. « Les deux dernières versions » dit ce qui est gardé, et
c'est ce que l'écran affiche. Un répertoire dont le nom n'est pas une version
n'est **pas** retiré : on ne supprime pas ce qu'on ne sait pas lire.

⚠️ **Aucun numéro de version en dur, nulle part.** Il est lu du tag de la
release, ou de celui du répertoire de cache, ou il est absent. Un numéro figé se
périme et devient un mensonge.

### L'app mobile

⚠️ **Aucun lien vers l'App Store tant qu'elle n'y est pas.** Un lien mort est
pire que pas de lien : il envoie chercher une application qui n'existe pas et
fait douter du reste de l'écran.

## 25. Profils de scan de ports partagés

Spécification d'origine : `docs/specs/2026-10-01-profils-de-scan-partages.md`,
qui porte les décisions et les raisons. Cette section ne dit que ce qui est
**branché**, et c'est elle qui fait foi pour qui écrit du code.

Avant : **quatre profils en dur** dans l'interface du hub, aucune base, aucun
écran d'édition — et de vrais profils modifiables côté sonde, invisibles du hub.

### Le hub fait autorité, et la suppression est un FAIT daté

⚠️ Même règle qu'au § 20 : **une suppression est écrite, jamais déduite d'une
absence**. Sans `deleted_at`, la première sonde qui n'a pas encore battu
recréerait le profil au battement suivant.

```sql
CREATE TABLE portscan_profiles (
  profile_id   TEXT PRIMARY KEY,
  name         TEXT NOT NULL,
  ports        TEXT NOT NULL,   -- JSON [22,80,443]. Vide = la sonde garde sa liste
  udp_ports    TEXT NOT NULL DEFAULT '[]',  -- JSON. Vide = ce profil ne fait pas d'UDP
  origin_probe TEXT REFERENCES probes(probe_id),  -- NULL = créé sur le hub
  created_at   INTEGER NOT NULL,
  updated_at   INTEGER NOT NULL,
  deleted_at   INTEGER,
  rev          INTEGER NOT NULL  -- révision qui a produit cette ligne
);
-- + probes.last_profiles_rev / last_profiles_rev_at : ce que chaque sonde a appliqué
```

⚠️ `ports` vide **n'est pas** une liste vide envoyée à la sonde : c'est « la
sonde garde la sienne ». La sonde traite déjà `[]` comme une absence, et
confondre les deux ferait un **scan complet** là où on croyait restreindre.

⚠️ `udp_ports` vide se lit autrement, et il faut le savoir : « ce profil ne
scanne pas d'UDP ». C'est le cas de **tous** les profils d'avant la v27 du
schéma — personne n'avait pu leur en donner, la colonne n'existait pas. Le
`DEFAULT '[]'` ne leur invente donc rien, contrairement au `DEFAULT 'hub'`
refusé au § 26 : il constate.

⚠️ Côté sonde, `udp_ports` **absent** de la réponse au battement veut dire « hub
antérieur à l'UDP » et ne touche à rien. Présent, le hub en fait autorité, liste
vide comprise — il peut le faire sans rien détruire puisque l'UDP monte avec le
profil.

⚠️ `origin_probe` est une **trace**, pas un droit : la sonde qui a créé un
profil n'a aucune autorité dessus.

### Routes

| Route | Rôle | Effet |
|---|---|---|
| `GET /api/portscan-profiles` | `viewer` | la liste, supprimés exclus. Compte restreint : `origin_probe` à `null` hors de sa portée (§ 27, F7) |
| `POST /api/portscan-profiles` | `operator` **et tous les sites** (`403` sinon, § 27 F7) | crée — `409` si le nom existe |
| `PATCH /api/portscan-profiles/{id}` | `operator` **et tous les sites** (`403` sinon, § 27 F7) | renomme / change les ports |
| `DELETE /api/portscan-profiles/{id}` | `operator` **et tous les sites** (`403` sinon, § 27 F7) | pose `deleted_at`, **ne supprime aucune ligne** |

Portée : **le hub entier** (décision 4). Un profil de scan n'est pas privé,
contrairement au profil RÉSEAU, qui décrit un site et reste sur la sonde — ces
routes ne passent donc par aucune garde de portée.

Les ports sont **triés et dédoublonnés** à l'écriture : le nombre de ports
annoncé à l'écran serait faux sinon, et deux profils identiques à l'ordre près
se liraient comme deux profils différents.

### Au battement : une révision, pas une liste

Le hub tient un **compteur de révision**, incrémenté à chaque création,
modification ou suppression. La sonde annonce `profiles_rev` — la dernière
révision qu'elle a **appliquée** — et le hub répond :

| Cas | Réponse |
|---|---|
| à jour | **le champ est omis**, et ça ne coûte rien |
| en retard | `portscan_profiles` = le **delta**, pierres tombales comprises, + `portscan_profiles_rev` |
| révision inconnue, trop ancienne, ou **supérieure à celle du hub** | la liste complète + `portscan_profiles_replace: true` |

```json
"portscan_profiles": [
  { "profile_id": "web", "name": "Web", "ports": [80,443], "deleted_at": null },
  { "profile_id": "x7", "name": "Caméras", "ports": [554], "deleted_at": 1790000000 }
],
"portscan_profiles_rev": 12,
"portscan_profiles_replace": false
```

🔴 **Le numéro de révision n'est PAS une date.** Il vient du hub, la sonde le
range et le rend tel quel : aucune horloge n'entre dans l'affaire. C'est la même
raison qu'au § 20, où la file voyage en **ancienneté** et non en horodatage —
les deux machines ne partageront jamais la même heure.

⚠️ **La sonde ne range la révision qu'APRÈS avoir écrit la liste.** Dans l'autre
ordre, une écriture ratée laisserait une sonde qui se croit à jour : le hub ne
lui enverrait plus jamais ce delta, et sa liste gèlerait sans que rien ne le
dise.

⚠️ Une sonde qui ne reçoit **pas** le champ ne touche à rien — hub plus ancien,
ou simplement « tu es à jour ». **Pas de champ ≠ liste vide**, sinon la première
sonde à parler à un vieux hub perdrait tous ses profils.

⚠️ Et elle ne supprime **jamais** un profil au motif qu'il est absent de la
liste reçue : c'est peut-être celui qu'elle vient de créer, parti au même
battement et pas encore ingéré. Sans cette règle, tout profil créé localement
disparaîtrait une minute après sa création.

### Montée depuis les sondes

La sonde annonce ses profils **dans le battement**, champ `portscan_profiles` de
la requête, avec la même forme que dans sa configuration (`id`, `name`,
`tcp_ports`, `udp_ports`). Le hub **ignore** ceux qu'il connaît — il fait
autorité — **ignore** ceux qu'il a supprimés, sinon la suppression se ferait
annuler par la première sonde qui n'a pas encore battu, et **ingère** les
inconnus avec `origin_probe` = cette sonde.

🔴 **Au battement, et pas seulement au dépôt de configuration.** La première
version ne branchait la montée que sur `POST /api/probes/{id}/config`, que seule
l'interface du bureau de la sonde déclenche, et seulement quand on touche à un
profil. Rien ne le rejoue : le 02/10, la sonde « Macos » avait un profil
« Perso » créé avant que le hub sache l'ingérer, et **rien dans le produit ne
l'aurait jamais fait remonter**. Le battement, lui, revient toutes les soixante
secondes — c'est le seul endroit où la montée est increvable.

⚠️ **Le hub réutilise l'identifiant donné par la sonde.** C'est ce qui fait
qu'un profil monté redescend sur la MÊME ligne, marqué comme venant du hub, au
lieu d'apparaître deux fois à l'écran de la sonde. Générer un identifiant neuf
à l'ingestion dédoublerait tout profil créé localement.

⚠️ **Ne montent ni les profils de base de l'application, ni ceux qui viennent
du hub.** Les premiers sont semés par le hub lui-même (décision 3) ; les seconds
lui appartiennent déjà, et les lui rendre ressusciterait, après une restauration
de sa base, un profil dont la pierre tombale a disparu avec la restauration.

⚠️ Le champ **absent** veut dire « cette sonde ne les annonce pas », jamais
« elle n'en a plus » : un profil ne se retire que par une pierre tombale posée
sur le hub.

⚠️ **L'UDP monte avec le profil** (`udp_ports`). Le hub ne modélisait que le TCP
jusqu'au 02/10 : son profil « Common » valait 16 ports TCP et zéro UDP là où le
MÊME profil, sur la sonde, en scanne six en UDP. L'ingérer à moitié serait pire
depuis que le hub en fait autorité — il réécrirait le profil **sans UDP** au
battement suivant, et détruirait un réglage que plus personne ne pourrait
reconstituer.

### Ce que la commande `port_scan` porte

```json
{ "kind": "port_scan",
  "args": { "ip": "10.0.0.12", "ports": [80,443], "udp_ports": [53],
            "profile_id": "common" } }
```

| Argument | Absent veut dire |
|---|---|
| `ports` | la sonde garde sa liste TCP |
| `udp_ports` | aucun scan UDP — **pas** « la liste UDP par défaut » |
| `profile_id` | aucune étiquette : l'écran de la sonde n'affichera pas de profil |

🔴 **`profile_id` est une étiquette, jamais une autorité.** La sonde la range
avec le résultat — comme elle le fait pour un scan lancé dans sa fenêtre — et ne
la valide **pas** : un identifiant qu'elle ne connaît pas encore (le profil
descendra au battement suivant) ne doit pas faire échouer le scan. Les ports
font foi.

Sans elle, un scan lancé depuis le hub ou depuis le téléphone s'affichait sur
l'écran de la sonde **sans aucun profil**, alors qu'un scan lancé dans sa
fenêtre montrait le sien — constaté le 02/10. La sonde résout le NOM depuis sa
propre liste : le hub n'a donc pas à l'envoyer, et un profil renommé s'affiche
avec son nom du moment.

### Quand une pierre tombale peut partir

Le hub connaît la révision de **chaque** sonde : une suppression dont la
révision est inférieure à la **plus petite du parc** n'a plus rien à apprendre à
personne, et la ligne s'en va.

⚠️ Les sondes **révoquées ou archivées** ne comptent pas dans ce minimum : une
machine partie à la benne bloquerait le nettoyage pour toujours.

⚠️ Une sonde simplement **éteinte** compte, et c'est voulu : le jour où elle
revient, elle doit apprendre les suppressions. Garde-fou : une révision plus
vieille que **90 jours** cesse de retenir le nettoyage, et la sonde qui revient
après ça reçoit la **liste complète** plutôt qu'un delta incomplet. Le hub
retient pour ça le **seuil de purge** (`portscan_purged_below_rev`) : une sonde
qui annonce moins que lui ne peut plus recevoir de delta honnête.

### 🔴 Le risque n'est pas le débordement, c'est le RECUL

`INTEGER` SQLite est signé sur 64 bits : un changement par seconde pendant un
siècle en consomme trois milliardièmes. **Aucune remise à zéro à écrire** — ce
serait elle, le danger.

Une base **restaurée** revient en arrière alors que les sondes ont gardé leur
révision. Une sonde à 42 face à un hub revenu à 38 n'apprendrait plus jamais
rien : le hub lui répondrait « tu es à jour » pour toujours. Deux gardes :

1. **au démarrage**, le compteur est relevé à `max(compteur, plus grande
   révision en table)` ;
2. une sonde qui annonce une révision **supérieure** à celle du hub est traitée
   comme inconnue et reçoit la liste complète. Le cas se répare de lui-même au
   premier battement.

### Les profils de base sont ceux de l'application sonde

Demande de Benjamin (02/10) : « de base les profils en local et sur le hub
doivent être les mêmes ». Le hub posait quatre listes maigres recopiées de son
ancienne interface — `Common` **sans aucun port**, `Web` avec huit, `Databases`
avec huit, plus un `Infra` — alors que l'application sonde en propose cinq, bien
plus fournies, UDP compris. Deux vérités pour un seul nom, et l'écran de la
sonde montrait les deux côte à côte.

La source est donc désormais `BUILTIN_PROFILES`
(`src/lib/stores/portscanProfiles.ts`) : `Common`, `Web`, `Databases`,
`Remote access`, `Full (extended)`, posés **au premier démarrage** et jamais
reposés ensuite — les reposer ressusciterait un profil supprimé exprès.

⚠️ **Ce sont des points de départ, pas des intouchables** : ils se modifient et
se suppriment comme les autres. Rien n'est verrouillé.

⚠️ Les deux listes ne peuvent pas partager de source — un module TypeScript du
bureau, une constante Rust du hub. Un test du hub
(`les_profils_de_base_sont_exactement_ceux_de_l_application_sonde`) fige les
listes attendues : s'il tombe après qu'on a touché aux profils de la sonde,
c'est la constante du hub qu'il faut recopier.

#### Mettre à niveau un hub DÉJÀ semé

Un hub en service porte les anciennes listes et, peut-être, des profils que
quelqu'un a créés ou retouchés. La mise à niveau ne touche donc que les lignes
**restées exactement telles qu'elles ont été semées** : même identifiant, même
nom, mêmes ports TCP, et pas un seul port UDP. C'est la comparaison avec la
valeur d'origine qui le dit — pas une colonne « modifié par un humain » qu'il
faudrait tenir à jour, et aucune supposition.

| Ligne | Ce qu'il advient |
|---|---|
| encore telle qu'elle a été semée | mise aux listes de la sonde |
| retouchée par quelqu'un | **laissée telle quelle** |
| créée par quelqu'un | jamais touchée |
| **supprimée** (`deleted_at`) | ni mise à niveau ni recréée |
| `remote`, `full` (nouvelles) | posées, sauf si le nom est déjà pris |

⚠️ Elle ne se rejoue **jamais** : après son passage, la ligne ne ressemble plus
au semis d'origine, et la comparaison ne protégerait donc plus rien d'une
seconde exécution — elle réécrirait un profil retouché depuis.

⚠️ **`Infra` reste.** L'application sonde n'a pas d'équivalent, mais rien ne se
supprime ici sans qu'on le demande : poser sa pierre tombale le ferait
disparaître de tout le parc. Il n'est ni mis à niveau ni retiré, et qui n'en
veut pas le supprime d'un clic.

⚠️ `infra` répétait `161` dans le code du hub : la ligne posée en base était
triée et dédoublonnée, et la comparaison se fait donc sur la liste normalisée.

🔴 **`Common` change de sens au passage**, et c'est voulu : ses ports étaient
**vides**, c'est-à-dire « la sonde garde sa liste ». Il porte maintenant les
seize ports TCP et six UDP du `Common` de l'application — exactement ce que la
sonde scannait avec son propre profil. Le comportement observé ne change pas,
le hub cesse seulement de déléguer.

### Ce que l'écran de la sonde affiche

L'écran de scan de ports de la sonde continue de marcher **seul** : ses profils
de base sont dans son code, ils ne montent pas et ne descendent pas. Un profil
venu du hub est marqué d'une étoile et l'écran **le dit** — l'éditer localement
tiendrait jusqu'au battement suivant, et laisser croire le contraire serait un
mensonge d'interface (§ 18).

🔴 **Une sonde rattachée à un hub n'affiche plus ses profils de base.** Elle
montre ce qu'elle a créé, et ce que le hub lui a livré. Décision de Benjamin,
02/10 — et c'est ce qui supprime les doublons à la racine : l'écran montrait
côte à côte trois paires de même nom aux contenus **différents** (`Common`
16 TCP/6 UDP en local contre 0/0 au hub, `Web` 13 contre 8, `Databases` 13/1
contre 8/0).

⚠️ Masquer sur le **nom** aurait caché des ports réellement scannés. Ne plus
afficher les profils de base n'en cache aucun, puisque le hub sème désormais
exactement les mêmes et fait autorité.

⚠️ C'est une décision d'**affichage**, pas une suppression : les profils de base
restent dans l'application et resservent tels quels le jour où la sonde est
désenrôlée. C'est le seul moment où ils servent encore.

⚠️ Le profil **actif** est résolu parmi ceux qui s'affichent. Sans ce repli, une
sonde qu'on vient d'enrôler garderait `builtin:common` comme profil actif,
devenu invisible : le sélecteur n'afficherait aucune sélection et le scan
partirait avec une liste de ports introuvable à l'écran.

## 26. D'où vient une commande ✅ implémenté

La file du §14 ne portait que le genre, les arguments et **le nom du compte**
(`created_by`). Or le même compte sert au navigateur du hub **et** à l'app sur
le téléphone du technicien (§22) : « claire » répond à « qui », jamais à
« depuis où ». Devant un scan de ports qu'on n'a pas lancé, les deux questions
se posent.

L'écran « Commandes » porte donc **deux colonnes** : « Par » (le compte) et
« Depuis » (l'origine). Pas une seule : les fondre en « claire (iPhone) »
rendrait illisibles les lignes qui n'ont pas d'origine, et ce sont justement
celles qu'il ne faut pas confondre avec le hub.

### Trois réponses, pas deux

| Affiché | En base (`probe_commands`) | Ce que ça veut dire |
|---|---|---|
| `Hub` | `origin = 'hub'` | lancée depuis une session de navigateur |
| le nom de l'appareil | `origin = 'device'` | lancée depuis un appareil appairé (§22) |
| `Inconnue` | `origin IS NULL` | **empilée avant cette version** |

```
GET /api/probes/{id}/commands
    → { "commands": [
        { "id": 44, "kind": "port_scan", …, "created_by": "claire",
          "origin": "device",
          "origin_device_id": "7f3c…", "origin_device_name": "iPhone de Claire" },
        { "id": 43, "kind": "speedtest", …, "created_by": "claire",
          "origin": "hub", "origin_device_id": null, "origin_device_name": null },
        { "id": 12, "kind": "discovery", …, "created_by": "claire",
          "origin": null, "origin_device_id": null, "origin_device_name": null }
      ]}
```

### 🔴 Une commande d'avant n'a PAS d'origine, et surtout pas « hub »

La migration v25 → v26 ajoute les trois colonnes **sans `DEFAULT`**. Une
commande empilée avant cette version garde donc `origin IS NULL`, et l'écran
écrit « Inconnue ».

Un `DEFAULT 'hub'` aurait été une ligne de SQL plus courte et un mensonge
permanent : il affirmerait qu'une commande de juillet est partie du navigateur
du bureau alors que personne ne le sait — sur la seule trace qui réponde, des
mois après, à « qui a lancé ce scan sur le réseau de Durand ». **Inventer une
provenance est pire que de n'en donner aucune.** Une colonne vide se lit ; une
colonne qui ment ne se rattrape pas.

Même règle côté interface : une valeur d'`origin` que la version chargée ne
connaît pas (un hub plus récent, un onglet resté ouvert pendant une mise à
jour) est rendue **inconnue**, jamais affichée brute et jamais prise pour
« hub ».

### Appareil renommé, appareil révoqué : le nom D'ALORS

`origin_device_name` porte le nom que l'appareil avait **à l'instant de
l'empilement**, figé dans la ligne. Il n'est **jamais** joint à
`paired_devices` à la lecture, et c'est le même arbitrage que
`reports.device_id` (§23).

Pourquoi le nom d'alors plutôt que celui d'aujourd'hui : un téléphone change de
main, et on le renomme en même temps. Afficher le nom courant attribuerait à
son nouveau porteur un scan lancé par l'ancien — exactement le défaut que
l'origine existe pour corriger. L'historique doit se lire comme il était vrai.

`origin_device_id` répond à l'autre question — « lequel, exactement » — et
**survit au renommage comme à la révocation** : il retrouve l'appareil dans
l'écran « Appareils » (§22), y compris révoqué et masqué, puisque rien n'y est
supprimé. Les deux colonnes, ou l'une des deux questions reste sans réponse.

⚠️ La révocation **ne change rien à l'affichage** : la ligne continue de porter
le nom d'alors. Un appareil révoqué n'est pas un appareil effacé, et la trace
d'un ordre lancé depuis lui est précisément ce qu'on vient relire après une
révocation.

### Aucune clé étrangère vers `paired_devices`

`origin_device_id` est un `TEXT` nu — comme `created_by`, juste à côté dans la
même table, qui ne référence pas `users`. Ce sont des **traces**, pas des
relations vivantes.

Les clés étrangères sont actives (`PRAGMA foreign_keys = ON`) : une référence
contrainte ferait **échouer l'INSERT** pour un identifiant que la base ne
retrouve pas, c'est-à-dire ferait échouer **la commande** pour un défaut de
journal. On perdrait l'ordre *et* sa provenance, dans le cas anormal où l'on
veut les deux. Et la contrainte n'achèterait rien : rien ne supprime un
appareil dans ce projet — on révoque, puis on masque (§22).

Conséquence assumée : si la ligne de l'appareil ne se relit pas à
l'empilement, l'origine reste `device` avec son identifiant seul, sans nom.
L'écran affiche alors l'identifiant. Retomber sur `hub` parce qu'un nom manque
affirmerait une provenance fausse ; « inconnue » effacerait ce qu'on sait.

### Ce qui n'est pas couvert

- **L'app iOS n'affiche pas l'origine.** Elle ne lit pas la file des commandes
  d'une sonde ; la colonne vit dans le hub web, là où les commandes se lisent
  déjà.
- **L'origine ne voyage pas jusqu'à la sonde.** `take_pending_commands` rend
  `{id, kind, args}` et rien d'autre : la sonde n'a pas à savoir qui a demandé
  pour exécuter, et le lui dire lui donnerait une donnée à journaliser sans
  usage.
- **Aucune ligne d'audit de plus.** `probe.command` nomme déjà le geste et son
  auteur ; deux entrées pour un seul clic feraient lire deux gestes.

## 27. Durcissement pour un hub exposé (audit RSSI du 16/11)

Préparé pour l'exposition publique d'un hub de démonstration (review App Store
de l'app iOS), et valable pour tous les hubs. Les findings sont ceux de
`audits/lanprobe-ios-2026-11-16/rssi-hub-demo.md` (F1 à F7) et
`audit-fable-securite-appstore.md` (A1 à A12).

### F1 — la portée se ferme au lieu de s'ouvrir

Voir § 17 : `users.scope_all` (v31), portée restreinte vide = rien, portée
illisible = `401`.

### F2 — Flux : liste blanche, `$` échappé, erreurs masquées

Voir § 3, `GET /api/probes/{id}/metrics`.

**Reste à faire : un jeton InfluxDB en lecture seule pour les lectures du
hub.** Le hub interroge toujours Influx avec le jeton opérateur. Frapper un
jeton de lecture (`mint_read_token`) est simple ; le tenir ne l'est pas : il
faut le sceller, le retrouver au redémarrage sans en frapper un nouveau à
chaque fois, le refrapper après une restauration de sauvegarde ou un Influx
réinitialisé, et retomber proprement quand il a été révoqué depuis Influx.
Écarté de ce correctif : la liste blanche et l'échappement ferment l'injection
à la source.

### F3 et F4 — limitation de débit, argon2, journal

**Limitation de débit, en mémoire** (`ratelimit.rs`). On compte les ÉCHECS, pas
les requêtes : qui se connecte vingt fois par jour ne voit jamais de `429`.
L'adresse est celle de `client_ip` — `X-Forwarded-For` n'est lu que depuis un
proxy de `trusted_proxies` ; une IPv6 compte pour son /64. Un redémarrage remet
les compteurs à zéro.

🔴 **Réservé avant, rendu après** (revue RSSI, N1). Chaque essai prend son
jeton AVANT la vérification (`Limits::take` : contrôle et décompte sous le même
verrou) et le rend s'il réussit (`Limits::refund`) — ou s'il n'a rien essayé :
portail argon2 plein, mot de passe juste mais code TOTP absent, aucune
cérémonie WebAuthn en cours. Compter l'échec APRÈS argon2 laissait une rafale
simultanée passer tout entière avant le premier décompte : 60 connexions
concurrentes donnaient 60 réponses `401` pour un budget de 10.

| Route | Clé | Budget |
|---|---|---|
| `POST /api/login`, `/api/login/passkey/finish`, `GET /api/sites` en `Basic` | adresse | 10 échecs / 5 min |
| les mêmes | compte visé (sans casse) | 10 échecs / 15 min |
| `POST /api/login/passkey/start` | adresse | 30 appels / 5 min |
| `POST /api/pair` | adresse | 10 échecs / 5 min |
| `POST /api/devices/token` | adresse | 30 échecs / 5 min |
| `POST /api/probes/enroll` | adresse (+ compte sur le chemin scripté) | 10 échecs / 5 min |
| `POST /api/me/password`, `DELETE /api/me/totp` (mot de passe courant) | adresse et compte, budgets de `/api/login` | 10 échecs / 5 min et / 15 min |

Refus : `429 { "error", "retry_after" }` et `Retry-After`, journalisé
`auth.throttled` sans acteur. Un TOTP faux compte comme un échec du compte :
c'est le budget par compte qui borne les six chiffres.

**Argon2 hors du réacteur et hors du verrou SQLite** : tout appel depuis un
handler passe par `web::off_reactor` (`spawn_blocking`) — connexion, `Basic`,
changement de mot de passe, création de compte, appairage, renouvellement de
jeton, enrôlement. Un compte inconnu paie un argon2 factice.

🔴 **Portail argon2 de 4 places pour tout le hub** (`ARGON2_CONCURRENCY`,
`web::off_reactor_argon2`, revue RSSI N1). `spawn_blocking` laissait jusqu'à
512 argon2 de 19 Mio tourner ensemble — plus de 9 Gio sans s'authentifier.
Passent par le portail : `/api/login`, `GET /api/sites` en `Basic`,
`/api/pair`, `/api/devices/token`, `/api/probes/enroll`, `POST /api/me/password`
et `DELETE /api/me/totp`. Portail plein : `429` immédiat avec `Retry-After: 1`,
la réservation est rendue, rien ne s'empile. La place est tenue jusqu'à la fin
du calcul, même si le client a raccroché. Hors portail, parce qu'ils exigent
une session web d'admin ou suivent une vérification déjà freinée : le hachage
d'un nouveau mot de passe (création de compte, réinitialisation, changement) et
la création d'un code d'appairage.

**`Basic` refusé à un compte qui a un second facteur** (TOTP ou clé d'accès).

**Codes d'appairage** : un seul valide par compte, recherche indexée, une
vérification (§ 22, migration v32).

**Échecs anonymes regroupés au journal** : un échec SANS acteur (compte inconnu,
code d'appairage faux, appareil inconnu, `429`) écrit la première ligne de sa
minute ; les suivants de la même action ne font que compter, et une ligne de
synthèse — « N échec(s) anonyme(s) de plus, regroupés » — s'écrit à la fermeture
de la fenêtre (tâche de fond, toutes les 60 s). Rien n'est effacé ; un échec qui
nomme un compte reste une ligne à lui.

⚠️ **Reste en l'état** : `consume_enroll_code` vérifie encore chaque code
d'enrôlement vivant en argon2, verrou tenu. Le risque est moindre — seul un
`operator` émet des codes d'enrôlement, et la route est désormais limitée — mais
le correctif de v32 s'y appliquerait tel quel.

⚠️ **Risque connu, non corrigé : le verrouillage d'un compte à la demande**
(revue RSSI, N3). Le budget par compte (10 échecs / 15 min) est contrôlé
**avant** toute vérification, et il couvre `/api/login`,
`/api/login/passkey/finish`, le `Basic` et l'enrôlement scripté. Quiconque
connaît un nom de compte peut donc, depuis n'importe quelle adresse, envoyer
dix mauvais mots de passe par quart d'heure : tant qu'il continue, toute
connexion web à ce compte répond `429` — le bon mot de passe **et** la clé
d'accès compris. Les appareils déjà appairés (`/api/devices/token`, autre
budget) ne sont pas touchés. Le nom se devine (`admin`, un prénom) ou se
confirme : `POST /api/login/passkey/start` répond `404` à un compte sans clé
d'accès.

Le mécanisme reste en l'état. **Consigne d'exploitation** :

- le nom du **compte démo** (review App Store) n'est **pas devinable** —
  aléatoire, pas `demo`, `review` ni `apple` — et ne figure dans aucune capture
  ni aucun texte public ; il ne circule que dans les notes de review ;
- un compte administrateur exposé sur Internet porte, de même, un nom qui ne
  se devine pas ;
- en cas de verrouillage observé (échecs `auth.login` répétés sur un même
  compte, puis des `auth.throttled`), un redémarrage du hub remet les
  compteurs à zéro.

### Session web seulement — ce qu'un jeton d'appareil n'atteint pas

🔴 Revue RSSI, N2 et suite. Un jeton d'appareil (`Identity.device_id`) reçoit
`403` et une ligne `access.denied` (« session web exigée ») sur toute route qui
règle la sécurité du compte ou administre le hub : depuis un téléphone volé,
chacune créait un accès qui survivait à la révocation de l'appareil. Couche
`web::web_session_only`, posée après l'authentification et le rôle.

Le critère : **l'app iOS l'appelle-t-elle ?** (`lanprobe-ios`,
`Sources/LanProbeCore/HubClient.swift` et `HubSession.swift`).

| Route | Rôle | Jeton d'appareil |
|---|---|---|
| `POST /api/pair`, `POST /api/devices/token` | publique | **app** |
| `GET /api/me`, `/api/me/totp`, `/api/me/passkeys` | viewer | **app** (lecture) |
| `GET /api/me/devices`, `PATCH /api/me/devices/{id}`, `POST …/revoke`, `…/archive` | viewer | **app** |
| `POST /api/me/pair-codes` | viewer | web seulement (A3) |
| `POST /api/me/password`, `/lang`, `/totp/start`, `/totp/confirm`, `DELETE /api/me/totp`, `POST /api/me/passkeys/start`, `/finish`, `DELETE /api/me/passkeys/{id}` | viewer | web seulement (N2) |
| `GET /api/sites`, `/api/probes`, `/api/settings`, `/api/settings/influx-advertise`, `/api/influx`, `/api/probe-release`, `/api/notifications/subscriptions`, `/api/portscan-profiles` | viewer | **app** (consultation) |
| `GET /api/probes/{id}/metrics`, `/uptime`, `/inventory`, `/sla`, `/sla.csv`, `/public-ips` | viewer | **app** |
| `GET`/`POST /api/sites/{id}/reports`, `GET /api/reports/{id}`, `/file` | viewer | **app** |
| `POST /api/enroll-codes` | operator | **app** (équiper un site depuis le terrain) |
| `POST /api/probes/{id}/realtime`, `/monitors/revive`, `/monitors/remove`, `GET`/`POST /api/probes/{id}/commands` | operator | **app** |
| `POST /api/sites`, `GET /api/enroll-codes/pending`, `PUT /api/networks/label`, `POST /api/settings/influx-advertise/test`, `PUT /api/notifications/subscriptions` | operator | web seulement |
| `PATCH`/`DELETE /api/sites/{id}`, `POST /api/sites/{id}/archive` | operator | web seulement |
| `PATCH`/`DELETE /api/probes/{id}`, `POST …/archive`, `…/rotate`, `…/revoke-token`, `…/reenroll-code` | operator | web seulement |
| `GET /api/packages`, `POST /api/packages/{p}/fetch`, `GET /api/packages/{p}/file` | operator | web seulement |
| `POST /api/portscan-profiles`, `PATCH`/`DELETE /api/portscan-profiles/{id}` | operator | web seulement |
| `GET /api/devices`, `POST /api/devices/{id}/revoke`, `…/rotate`, `…/archive` | admin | web seulement |
| `PUT /api/settings`, `PUT /api/settings/influx-advertise`, `POST /api/influx/read-token`, `GET /api/influx/read-tokens`, `DELETE /api/influx/read-tokens/{id}` | admin | web seulement |
| `GET`/`POST /api/users`, `PATCH /api/users/{u}`, `POST /api/users/{u}/password` | admin | web seulement |
| `GET /api/audit`, `GET /api/notifications`, `PUT`/`DELETE /api/notifications/webhook`, `…/smtp`, `POST /api/notifications/test`, `…/test/{channel}` | admin | web seulement |
| `POST /api/backup`, `GET /api/backups`, `GET`/`POST /api/backups/{file}`, `POST /api/backup/restore`, `…/restore/{file}` | admin | web seulement |

⚠️ Une route ajoutée demain dans l'un de ces groupes en hérite. Une route que
l'app se met à appeler doit, elle, quitter son groupe « web seulement » — et
la table ci-dessus avec.

### A3 — un appareil n'émet pas de code d'appairage

`POST /api/me/pair-codes` refuse (`403`, ligne d'audit `device.pair_code` en
échec) un appel authentifié par un jeton d'appareil : une session web est
exigée, pour tous les comptes. Un téléphone volé émettait sinon un code avec
son jeton, appairait un second appareil, et ce second survivait à la révocation
du premier.

**Ni les réglages de sécurité du compte (revue RSSI, N2).** Les mêmes routes que
le verrou démo — `POST /api/me/password`, `POST /api/me/lang`,
`POST /api/me/totp/start`, `/confirm`, `DELETE /api/me/totp`,
`POST /api/me/passkeys/start`, `/finish`, `DELETE /api/me/passkeys/{id}` —
répondent `403` (ligne `access.denied`) à un jeton d'appareil, pour tous les
comptes. Un téléphone volé y posait sinon sa clé d'accès, son TOTP ou un
nouveau mot de passe, qui survivaient à sa révocation. Restent ouverts à
l'appareil : les lectures (`GET /api/me`, `/api/me/totp`, `/api/me/passkeys`)
et `/api/me/devices*`, dont l'app se sert.

### Mode démo — un compte partagé entre inconnus

Pour la review App Store : le relecteur se connecte au hub web avec le compte
démo, émet un code depuis « Mon compte → Appairer un téléphone » (session web,
§ 22), et le saisit dans l'app. **Aucune route publique ne distribue de code** :
écartée à la demande du propriétaire (pas de bouton « Try the demo hub »).

`users.demo` (v33), posé par un `admin` seul (`PATCH /api/users/{u}
{"demo": true}`), refusé sur un `admin`, et un compte démo ne devient pas
`admin`. `GET /api/me` rend `demo`.

| Pour un compte démo | Comportement |
|---|---|
| `POST /api/me/password`, `POST /api/me/lang`, `POST /api/me/totp/start`, `/confirm`, `DELETE /api/me/totp`, `POST /api/me/passkeys/start`, `/finish`, `DELETE /api/me/passkeys/{id}` | `403`, ligne `access.denied` |
| `POST /api/me/pair-codes` | permis depuis une **session web** ; `403` depuis un appareil (A3, comme tout compte) ; un seul code valide |
| `GET /api/me/devices` | l'appareil appelant seul ; aucun depuis une session web |
| `PATCH`/`revoke`/`archive` sur `/api/me/devices/{id}` | `404` pour tout autre appareil que l'appelant |
| appareils appairés | **révoqués** (jamais supprimés) après `LANPROBE_WEB_DEMO_DEVICE_DAYS` jours d'âge, 7 par défaut, par la tâche d'entretien (toutes les 6 h). Une ligne d'audit système `device.revoke` par appareil |

⚠️ La révocation par âge est une exception assumée au § 22 (« aucune
révocation par inactivité ») : elle ne vise que les comptes démo, dont les
appareils n'ont personne pour les révoquer.

Configuration recommandée du compte : `viewer`, portée restreinte au seul site
de démonstration (`all_sites: false`), `lang = en`, `demo = true`.

### A5 et C1 — l'adresse et l'empreinte annoncées à l'app

Voir § 22, « Ce que le QR transporte ». `hub_url()` lit `X-Forwarded-Proto`
d'un proxy de confiance (`client_ip::is_trusted`), comme `is_https` pour le
cookie ; l'empreinte du certificat du hub n'est annoncée que si c'est bien lui
que le téléphone verra.

⚠️ **Cas que le hub ne voit pas** : un proxy NON déclaré dans `trusted_proxies`,
devant un hub en TLS, joint sous l'adresse publique. Déclarer le proxy, ou
couper le TLS du hub (recommandé derrière un proxy).

### A12 et F7 — la configuration du hub n'est pas celle d'un site

Un compte **restreint à des sites** (§ 17) :

| Route | Comportement |
|---|---|
| `GET /api/settings` | réponse réduite à `heartbeat_interval_secs`, `notify_events`, `realtime_duration_min`, `realtime_window_min`, `realtime_heartbeat_secs`, `report_days` |
| `GET /api/influx`, `GET /api/settings/influx-advertise` | `403`, ligne `access.denied` |
| `GET /api/portscan-profiles` | lisible (l'app iOS la lit) ; `origin_probe` à `null` si la sonde est hors de sa portée |
| `POST`/`PATCH`/`DELETE /api/portscan-profiles*` | `403` même pour un `operator` : un profil vaut pour toutes les sondes du hub |

Un `admin` et tout compte « tous les sites » ne voient aucun changement.
L'interface tolère la réponse réduite (champs absents laissés vides).

### F6 — la file des rapports n'appartient pas à un seul compte

L'ouvrier prépare un rapport à la fois pour tout le hub. `POST
/api/sites/{id}/reports` répond `429` (ligne `report.request` en échec) si le
compte a déjà un rapport `preparing` demandé il y a moins d'une heure, ou
`REPORTS_PER_HOUR` (20) demandes sur l'heure glissante. Une préparation de plus
d'une heure — hub arrêté en pleine génération — ne bloque plus. Aucune colonne
ajoutée : le décompte lit `reports.requested_by` et `requested_at`.


## 28. Ce que l'interface web lit pour la bande de battement (DA « Relevé »)

**Aucune route nouvelle.** La bande de battement 24 h du parc, la perte 24 h
et la latence de passerelle de chaque ligne sont lues sur des routes déjà
décrites :

| Ce qu'affiche le parc | Route | Paramètres |
|---|---|---|
| Bande de 96 quarts d'heure | `GET /api/probes/{id}/metrics` | `measurement=internet_status`, `range=-24h`, `max_points=96` — champ texte `state` |
| Perte 24 h de la passerelle | `GET /api/probes/{id}/uptime` | `range=-24h` — `100 − uptime_pct` de la cible passerelle |
| Latence de la passerelle | `GET /api/probes` | `monitors[]` annoncés par la sonde |

Le parc relit ces deux routes au plus toutes les 5 min par sonde, quatre
sondes à la fois (`web-ui/src/lib/fleet-beats.ts`), à part de son
rafraîchissement de 30 s.

L'état **Dégradée** n'a pas de champ à lui : il se déduit d'une sonde fraîche
(`last_seen` de moins de trois cadences) dont `internet_state` vaut `limited`
ou `offline` (`web-ui/src/lib/probe-state.ts`). **Jamais vue** est une sonde
dont `last_seen` est nul.
