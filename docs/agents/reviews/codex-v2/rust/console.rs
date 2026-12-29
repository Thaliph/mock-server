//! Rust 2024. Standalone design study. No dependency, data collection or write access.
#![forbid(unsafe_code)]
use std::fmt::Write as _;
const STYLE: &str = r#"
*{box-sizing:border-box}body{margin:0;background:#eef2f8;color:#182b47;font:16px 'OpenAI Sans',system-ui,sans-serif;font-variant-numeric:tabular-nums}main{max-width:1660px;min-width:1180px;margin:auto;padding:26px 36px}header,.row,nav,.pill,.flow,.cards,.line,.between{display:flex;align-items:center;gap:14px}header{background:#102640;color:white;height:76px;padding:0 36px}header b{font-size:29px;letter-spacing:-1.6px;margin-right:24px}header b i{color:#50e0c3}nav{gap:4px}nav label{padding:27px 15px;color:#c1cee1;font-size:15px;font-weight:600;height:76px}label{cursor:pointer}label:hover{filter:brightness(.85)}.end{margin-left:auto}.between{justify-content:space-between}h1,h2,h3,p{margin:0}h1{font-size:32px;letter-spacing:-1px}h2{font-size:21px;letter-spacing:-.4px}h3{font-size:17px}p,small{color:#566a86;line-height:1.55}small{font-size:14px}.box,.cards>div{border:1px solid #d5deeb;background:white;border-radius:14px;padding:21px 23px}.cards{margin:18px 0;align-items:stretch}.cards>div{flex:1;padding:15px 20px}.cards strong{display:block;font-size:28px;letter-spacing:-.8px;margin:5px 0}.cards small{display:block}.pill{display:inline-flex;font-weight:650;font-size:14px;padding:6px 11px;border-radius:7px;gap:7px;white-space:nowrap}strong,.pill{color:var(--c)}.pill:before{content:'';border-radius:50%;width:7px;height:7px;background:var(--c)}.pill{background:color-mix(in srgb,var(--c) 11%,white)}.g{--c:#00766b}.b{--c:#215fcb}.v{--c:#7643c4}.r{--c:#bf334f}.a{--c:#aa5400}.n{--c:#526883}.switch{display:flex;gap:5px;background:#dfe6f0;border-radius:10px;padding:4px}.switch label,.pause{padding:9px 13px;font-size:15px;font-weight:550;border-radius:7px}.pause{background:#fff;border:1px solid #d7dfea}.body{display:grid;grid-template-columns:2.6fr 1fr;gap:16px;margin-top:16px}.dark{background:radial-gradient(#29435f 1px,transparent 1.1px) 0 0/19px 19px,#102640;color:white;min-width:0}.dark small{color:#bbd1e4}.dark svg{width:100%;height:auto;display:block;margin:10px 0}.motion{stroke-dasharray:3 18;stroke-linecap:round;animation:travel 1.4s linear infinite}@keyframes travel{to{stroke-dashoffset:-84}}#pause:checked~main .motion{animation-play-state:paused}#pause:checked~main .pause{background:#1b4162;color:white}@media(prefers-reduced-motion:reduce){.motion{animation:none}}input{position:absolute;left:-100vw}article,.scenario{display:none}.line{justify-content:space-between;padding:13px 0;border-bottom:1px solid #e6ecf2;font-size:15px}.line b{font-weight:600}.note{font-size:15px;line-height:1.55;border-radius:9px;background:#eff5fc;color:#304e70;padding:15px;margin-top:17px}.info{margin-top:16px}.info p{margin-top:6px}.dark .note{background:#203d58;color:#dcecff}.ey{font-size:13px;letter-spacing:1.5px;font-weight:650;color:#637994}.dark .ey{color:#a6c4dc}table{border-collapse:collapse;width:100%;margin-top:12px}td,th{text-align:left;border-bottom:1px solid #e5ebf3;padding:14px 9px;font-size:15px}th{font-weight:550;background:#f4f7fb;color:#506682}td:first-child{font-weight:640}tr:last-child td{border-bottom:0}.pair{display:grid;grid-template-columns:1fr 1fr;gap:16px;margin:16px 0}.flow{gap:6px;margin:24px 0;align-items:stretch}.stage{background:#1d3853;border-radius:12px;padding:16px;flex:1;min-width:0;border:1px solid #3c5974}.stage h3{margin:9px 0}.flow .arrow{color:#65dfc5;align-self:center;font-size:22px}.foot{display:flex;gap:20px;align-items:center;color:#5d7189;font-size:13px;margin-top:15px}.foot label{font-weight:bold;color:#146966}.stack{height:13px;display:flex;border-radius:5px;overflow:hidden;background:#d4dfeb;margin:12px 0 19px}.stack i{display:block;background:var(--c)}.txt{color:#4d627e}code{font:14px monospace}.modes{display:flex;align-items:center;gap:8px}article>p{margin-top:5px}.dark .line{border-color:#35516e}em{font-style:normal;color:#81efd2;font-weight:600}a{color:inherit}@media print{header{print-color-adjust:exact}body{zoom:.68}}
"#;
fn tag(c: &str, t: &str) -> String {
    format!("<span class='pill {c}'>{t}</span>")
}
fn line(t: &str, v: &str) -> String {
    format!("<div class=line><span>{t}</span><b>{v}</b></div>")
}
fn cards(list: &[(&str, &str, &str, &str)]) -> String {
    let mut o = String::from("<div class=cards>");
    for (t, v, d, c) in list {
        write!(
            o,
            "<div class={c}><small>{t}</small><strong>{v}</strong><small>{d}</small></div>"
        )
        .unwrap();
    }
    o + "</div>"
}
fn table(header: &str, rows: &[&str]) -> String {
    let mut s = String::from("<table><tr>");
    for h in header.split('|') {
        write!(s, "<th>{h}</th>").unwrap();
    }
    s.push_str("</tr>");
    for row in rows {
        s.push_str("<tr>");
        for x in row.split('|') {
            let val = if let Some((c, t)) = x.split_once('~') {
                tag(c, t)
            } else {
                x.into()
            };
            write!(s, "<td>{val}</td>").unwrap();
        }
        s.push_str("</tr>");
    }
    s + "</table>"
}
const G: &str = "#54dfbf";
const B: &str = "#83b9ff";
const A: &str = "#ffbf68";
const V: &str = "#c7a6ff";
const R: &str = "#ff839d";
const N: &str = "#8aa3bd";
fn node(x: i32, y: i32, title: &str, desc: &str, color: &str) -> String {
    format!(
        r#"<g transform="translate({x} {y})"><rect width="187" height="76" rx="12" stroke="{color}" fill="rgb(29,55,83)" stroke-width="1.6"/><circle fill="{color}" cx="17" cy="24" r="5"/><text fill="white" x="30" y="30" font-size="18" font-weight="650">{title}</text><text x="12" y="58" font-size="14" fill="{color}">{desc}</text></g>"#
    )
}
fn edge(path: &str, color: &str, moving: bool) -> String {
    let still = if moving {
        "opacity='.55'"
    } else {
        "stroke-dasharray='6 6'"
    };
    let mut s = format!("<path d='{path}' fill='none' stroke='{color}' stroke-width='2' {still}/>");
    if moving {
        write!(
            s,
            "<path d='{path}' class='motion' fill='none' stroke='{color}' stroke-width='5'/>"
        )
        .unwrap();
    }
    s
}
fn label(x: i32, y: i32, t: &str, color: &str) -> String {
    format!(
        "<text text-anchor='middle' font-weight='600' x='{x}' y='{y}' fill='{color}' font-size='16'>{t}</text>"
    )
}
#[derive(Clone, Copy, Debug, PartialEq)]
enum State {
    Live,
    Mock,
    Partial,
    Breaker,
    Quota,
    Lost,
}
use State::*;
const SCENARIOS: [State; 6] = [Live, Mock, Partial, Breaker, Quota, Lost];
impl State {
    fn title(self) -> &'static str {
        match self {
            Live => "Discovery",
            Mock => "Mock total",
            Partial => "Mixte",
            Breaker => "Circuit ouvert",
            Quota => "Quota futur",
            Lost => "Signal perdu",
        }
    }
    // Logical decisions over a single 60 s window, with retries excluded.
    fn counts(self) -> Option<(u32, u32, u32)> {
        match self {
            Live => Some((2400, 0, 0)),
            Mock => Some((0, 2400, 0)),
            Partial => Some((600, 1800, 0)),
            Breaker | Quota => Some((0, 0, 2400)),
            Lost => None,
        }
    }
    fn rates(self) -> Option<(u32, u32)> {
        self.counts()
            .map(|(r, _, _)| (128 * r / 2400, 864 * r / 2400))
    }
}
fn scenario(i: usize, s: State) -> String {
    let (c, badge, mode, cause, detail, subtitle, terminal, err) = match s {
        Live => (
            "g",
            "Routage confirmé",
            "Discovery",
            "Endpoint choisi",
            "Le proxy de Toto transmet les requêtes à Tata. Les 60 réponses 5xx sont comptées côté appelant. La réception du pod est corrélée dans ce scénario.",
            "3 / 3 discovery",
            "Tata · réel",
            "2,50 %",
        ),
        Mock => (
            "v",
            "Réponse locale",
            "Mock",
            "Contrat panier v3",
            "Le proxy de Toto répond localement. Le contrôle indépendant des sorties est complet dans cet exemple. Les autres routes de Toto restent à vérifier.",
            "3 / 3 mock",
            "Tata · coupé",
            "0 %",
        ),
        Partial => (
            "a",
            "Isolement rompu",
            "Mixte",
            "Déploiement en cours",
            "Sur trois pods, deux appliquent le mock et un reste en discovery. Les parts de trafic sont mesurées indépendamment du nombre de pods. 600 appels atteignent encore Tata.",
            "2 mock · 1 discovery",
            "Tata · partiel",
            "0 %",
        ),
        Breaker => (
            "r",
            "Refus du proxy",
            "Discovery",
            "breaker-open",
            "Les slots sont occupés par des flux longs. Chaque nouvel appel illustré reçoit un 503 local sans tentative vers Tata. Les connexions déjà établies peuvent encore transporter des données.",
            "3 / 3 discovery",
            "Tata · protégé",
            "100 %",
        ),
        Quota => (
            "a",
            "Proposition future",
            "Discovery",
            "Quota épuisé",
            "Projet de règle applicative par route. Les nouveaux appels sont refusés localement avec 429. Ce scénario est prospectif. Le limiteur actuel de l’API du contrôleur a un autre périmètre.",
            "3 / 3 discovery",
            "Tata · suspendu",
            "0 %",
        ),
        Lost => (
            "n",
            "Indéterminé",
            "Inconnu",
            "Rapport expiré",
            "Dernier rapport à 14 h 21. Le chemin réel, la présence du mock et les débits de la dernière minute sont inconnus. Le verdict d’isolement est suspendu.",
            "État périmé",
            "Tata · inconnu",
            "—",
        ),
    };
    let (real, local, denied) = s
        .counts()
        .map(|(r, l, d)| (r.to_string(), l.to_string(), d.to_string()))
        .unwrap_or_else(|| ("—".into(), "—".into(), "—".into()));
    let (tx, rx) = s
        .rates()
        .map(|(a, b)| (format!("{a} kbit/s →"), format!("← {b} kbit/s")))
        .unwrap_or_else(|| ("— kbit/s".into(), "— kbit/s".into()));
    let active = matches!(s, Live | Partial);
    let cut = matches!(s, Mock | Partial | Breaker | Quota);
    let alt = match s {
        Mock | Partial => V,
        Breaker => R,
        Quota => A,
        _ => N,
    };
    let mut svg = String::from(
        "<svg viewBox='0 0 960 366' role='img' aria-label='Trajet Gateway, Toto puis Tata ou traitement local'>",
    );
    svg += &edge("M197 117 H371", G, true);
    svg += &label(284, 96, "HTTPRoute →", G);
    svg += &label(284, 145, "/panier", B);
    svg += &edge("M558 94 H761", if active { G } else { N }, active);
    svg += &edge("M761 135 H558", if active { B } else { N }, active);
    svg += &label(659, 77, &tx, if active { G } else { N });
    svg += &label(659, 164, &rx, if active { B } else { N });
    if !active {
        svg += &label(
            659,
            121,
            if s == Lost {
                "?  Inconnu"
            } else {
                "×  Aucun envoi"
            },
            if s == Lost { N } else { R },
        );
    }
    svg += &edge("M464 155 V274 Q464 290 480 290 H760", alt, cut);
    svg += &label(
        612,
        269,
        match s {
            Mock => "2 400 locales →",
            Partial => "1 800 locales →",
            Breaker => "2 400 × 503 →",
            Quota => "2 400 × 429 →",
            Lost => "Inconnu",
            _ => "Inactif",
        },
        alt,
    );
    svg += &node(10, 79, "Gateway web", "HTTPS · 443", G);
    svg += &node(
        371,
        79,
        "Toto",
        subtitle,
        if s == Lost {
            N
        } else if s == Partial {
            A
        } else if s == Mock {
            V
        } else {
            G
        },
    );
    svg += &node(761, 79, "Tata", terminal, if active { G } else { N });
    svg += &node(
        761,
        251,
        if matches!(s, Breaker | Quota) {
            "Refus local"
        } else {
            "Mock local"
        },
        match s {
            Mock | Partial => "panier · v3",
            Breaker => "503 · breaker",
            Quota => "429 · futur",
            Lost => "Inconnu",
            _ => "Aucun contrat actif",
        },
        alt,
    );
    svg += &label(108, 43, "ENTRÉE", N);
    svg += &label(464, 43, "APPELANT", N);
    svg += &label(854, 43, "DÉPENDANCE", N);
    svg += &format!(
        "<text x='14' y='248' fill='{N}' font-size='14'>Décisions de Toto</text><text x='14' y='282' fill='white' font-size='23' font-weight='600'>{cause}</text><text x='14' y='312' fill='{N}' font-size='15'>GET /panier · shop</text></svg>"
    );
    let mut out = format!("<section class='scenario state{i}'>");
    out += &cards(&[
        (
            "Décisions observées",
            if s == Lost { "—" } else { "2 400" },
            "Nouveaux appels · 60 s",
            "b",
        ),
        (
            "Envoyés vers Tata",
            &real,
            "Requêtes de ce scénario",
            if s == Partial { "r" } else { "g" },
        ),
        ("Réponses du mock", &local, "Traitement local", "v"),
        (
            "Refus à la source",
            &denied,
            "Sans appel amont",
            if matches!(s, Breaker | Quota) {
                "r"
            } else {
                "n"
            },
        ),
    ]);
    out += &format!(
        "<div class=body><div class='box dark'><div class=between><h2>Gateway → Toto → Tata</h2><small>Vue de Toto · corps HTTP · scénario fictif</small></div>{svg}<small>→ Requête &nbsp; / &nbsp; ← Retour &nbsp; / &nbsp; Violet = mock &nbsp; / &nbsp; Pointillés = pas de trajet confirmé</small></div><div class=box>{}<h2 style='margin:14px 0 6px'>{cause}</h2><p>{detail}</p>{}{}{}<div class=note>Les débits par destination demandent une nouvelle instrumentation. Les chiffres concernent les nouveaux appels de cette route.</div></div></div>",
        tag(c, badge),
        line("Mode effectif", mode),
        line("5xx / réponses", err),
        line(
            "429 / réponses",
            if s == Quota {
                "100 %"
            } else if s == Lost {
                "—"
            } else {
                "0 %"
            }
        )
    );
    out += "<div class='box info'><h3>Comment lire les flèches</h3><p>Le mouvement indique le sens. Les chiffres mesurent les corps envoyés et reçus par Toto sur la minute. La réponse locale garde son propre compteur. Zéro exige une observation complète. Une donnée absente s’affiche « — ».</p></div></section>";
    out
}

fn group(title: &str, txt: &str, rows: &[&str]) -> String {
    let mut s = format!("<div class=box><h2>{title}</h2><p>{txt}</p>");
    for x in rows {
        let (k, v) = x.split_once('|').unwrap();
        s += &line(k, v);
    }
    s + "</div>"
}
fn chain(items: &[(&str, &str, &str)]) -> String {
    let mut s = String::from("<div class=flow>");
    for (i, (k, t, v)) in items.iter().enumerate() {
        if i > 0 {
            s += "<span class=arrow>→</span>"
        }
        write!(
            s,
            "<div class=stage><span class=ey>{k}</span><h3>{t}</h3><small>{v}</small></div>"
        )
        .unwrap();
    }
    s + "</div>"
}
fn inventory() -> String {
    let mut o = cards(&[
        ("Pods attendus", "12", "4 déploiements", "b"),
        ("Équipés", "11 / 12", "1 pod hors proxy", "a"),
        ("Mode mock", "5", "Dont 2 sur Toto", "v"),
        ("Sorties interdites", "600", "Toto → Tata · 60 s", "r"),
    ]);
    o += "<div class='box dark'><div class=between><h2>Mode reçu par chaque pod</h2><small>La couleur indique le mode, la table montre le trafic réel.</small></div>";
    o += &chain(&[
        ("FRONT · 3/3", "<em>3 discovery</em>", "Capture active"),
        ("TOTO · 3/3", "2 mock · 1 discovery", "Mode non convergé"),
        ("TATA · 2/2", "2 proxy seul", "Mode none"),
        ("STOCKS · 3/4", "3 mock · 1 absent", "Couverture partielle"),
    ]);
    o += "<small>5 mock &nbsp; • &nbsp; 4 discovery &nbsp; • &nbsp; 2 proxy seul</small></div>";
    o += "<div class='box info'><h2>Contrats et chemins observés · 60 secondes</h2>";
    o += &table(
        "Source → cible|Règle voulue|Mock local|Réel|Refus|Verdict",
        &[
            "Toto → Tata|GET /panier · v3|1 800|600|0|r~Isolement rompu",
            "Toto → Taxes|POST /tva · v4|518|0|2|a~2 contrats absents",
            "Front → Toto|Discovery|0|2 400|0|g~Réel attendu",
            "Stocks → ERP|Mock strict|940|—|0|n~Un pod invisible",
            "Stocks → Télémétrie|Exception autorisée|0|36|0|b~Relais déclaré",
            "Tata → Catalogue|Proxy seul|0|600|0|g~Pas de capture",
        ],
    );
    o += "</div><div class=note><b>Le mode appartient au proxy. Le résultat appartient à l’appel.</b> Une seule sortie interdite suffit à invalider le tir. Un pod invisible interdit de conclure à l’isolement sur son périmètre.</div>";
    o
}
fn controller() -> String {
    let mut o = cards(&[
        ("Réplicas prêts", "2 / 2", "API du contrôleur", "g"),
        ("Inventaire Kubernetes", "5 / 6", "1 watch en retard", "a"),
        ("Dernier contact", "94 s", "Toto · pod 03", "r"),
        ("Politique reçue", "2 / 3", "Toto · revision 42", "v"),
    ]);
    o += "<div class='box dark'><div class=between><h2>Cycle de réconciliation</h2><small>État souhaité → état effectivement observé</small></div>";
    o += &chain(&[
        ("01 · DÉSIRÉ", "Git / API", "Toto · mock · v42"),
        ("02 · INVENTAIRE", "Watches K8s", "Pods en retard"),
        ("03 · CALCUL", "Vue + politique", "2 versions actives"),
        ("04 · DIFFUSION", "Pull des proxys", "2/3 en mock"),
        ("05 · RETOUR", "Événements", "600 appels réels"),
    ]);
    o += "<div class=note><em>Boucle de retour</em> &nbsp; Les proxys poussent les rapports éligibles. Valkey conserve les contrats et résultats. Le contrôleur actualise les statuts. La télémétrie suit une voie de collecte séparée.</div></div><div class=pair>";
    o += &group(
        "Synchronisation du contrôle",
        "Vérifier la cause avant de relancer les applications.",
        &[
            "Services et EndpointSlices|Synchronisés",
            "Pods · dernière mise à jour|94 s · à vérifier",
            "Construction de la vue · p95|42 ms",
            "Valkey · PING / écriture p95|OK / 18 ms",
        ],
    );
    o += &group(
        "Ce que les pods appliquent",
        "Un rollout n’est requis que si l’injection ou le réglage l’impose.",
        &[
            "toto-01 · mock|Révision 42",
            "toto-02 · mock|Révision 42",
            "toto-03 · discovery|Révision 41",
            "Couverture de collecte|3/3 proxys",
        ],
    );
    o += "</div><div class=box><h2>Chronologie · événements liés</h2>";
    o += &table(
        "UTC|Source|Événement|Décision opérateur",
        &[
            "14 h 28 min 26 s|toto-03|Dernier contact mesh|Vérifier le pull et le réseau",
            "14 h 29 min 00 s|GitOps|Toto passe en mock|Attendre les 3 confirmations",
            "14 h 30 min 00 s|Admission du tir|r~Convergence incomplète|Bloquer le tir et ouvrir les logs",
        ],
    );
    o += "</div>";
    o
}
fn gateway() -> String {
    let mut o = cards(&[
        ("Gateway web", "Programmed", "1 listener actif · HTTPS", "g"),
        ("HTTPRoutes acceptées", "3 / 3", "Parent Gateway web", "b"),
        (
            "Références valides",
            "2 / 3",
            "Une autorisation manque",
            "r",
        ),
        (
            "Entrées HTTP",
            "2 460",
            "Sur les 60 dernières secondes",
            "b",
        ),
    ]);
    o += "<div class='box dark'><div class=between><h2>Point d’entrée · shop.example</h2><small>Trafic nord–sud · trajet de la route panier</small></div>";
    o += &chain(&[
        ("GATEWAYCLASS", "mimic", "Contrôleur Gateway"),
        ("GATEWAY", "edge / web", "HTTPS · 443"),
        ("HTTPROUTE", "shop / panier", "PathPrefix /panier"),
        ("BACKENDREF", "shop / toto", "Service · 80"),
        ("ENDPOINT", "Pod Toto", "3 réplicas prêts"),
    ]);
    o += "<small>Le TLS de la façade s’arrête au listener. Vérifier séparément le transport entre la Gateway et le backend.</small></div><div class='box info'><h2>Conditions par parent et par route</h2>";
    o += &table(
        "Route|Parent|Accepted|ResolvedRefs|Backend|Appels / 60 s",
        &[
            "/panier|web · https|g~True|g~True|shop/toto|2 400",
            "/offres|web · https|g~True|g~True|promo-a / promo-b|48",
            "/facture|web · https|g~True|r~RefNotPermitted|finance/facture|12",
        ],
    );
    o += "</div><div class=pair><div class=box><h2>Répartition · /offres</h2><p>Poids demandés 75 / 25 &nbsp; · &nbsp; Observé 35 / 13 sur 48 requêtes</p><div class=stack><i class=b style='width:72.92%'></i><i class=v style='width:27.08%'></i></div><small>Échantillon trop petit pour conclure à un défaut de répartition.</small></div><div class=box><h2>Pourquoi /facture échoue</h2><p>La route est attachée. Le namespace finance n’a pas autorisé ce backend. Vérifier le ReferenceGrant côté destination et le statut du parent concerné.</p><div class=note>Vue Service distincte pour les routes internes GAMMA.</div></div></div>";
    o
}
fn protection() -> String {
    let mut o = cards(&[
        ("Toto · pod 01", "20 / 20", "Slots occupés vers Tata", "r"),
        ("Toto · pod 02", "7 / 20", "Capacité locale restante", "g"),
        ("Toto · pod 03", "9 / 20", "Capacité locale restante", "g"),
        ("Refus locaux", "84", "503 breaker-open · 60 s", "a"),
    ]);
    o += "<div class=pair><div class=box><h2>Concurrence par appelant</h2><p>Occupation proposée · détail par pod et backend</p>";
    for (p, n) in [("toto-01", 20), ("toto-02", 7), ("toto-03", 9)] {
        o += &line(p, &format!("{n} / 20"));
        write!(
            o,
            "<div class=stack><i class='{}' style='width:{}%'></i></div>",
            if n == 20 { "r" } else { "g" },
            n * 5
        )
        .unwrap();
    }
    o += "</div><div class='box dark'><div class=between><h2>Protection du backend</h2>";
    o += &tag("a", "Partiellement saturé");
    o += "</div><div class=note>Le total agrégé de 36 / 60 masque la saturation de toto-01. Une nouvelle requête de ce pod peut recevoir un refus local.</div>";
    o += &line("Limite par pod appelant", "20 requêtes");
    o += &line("Requête refusée", "0 tentative réseau");
    o += &line("Endpoint éjecté", "1 · vue de toto-02");
    o += "<div class=note>Un flux long occupe son slot. L’éjection d’un endpoint est une décision distincte de la saturation.</div></div></div><div class=box><h2>Quel mécanisme a répondu ?</h2>";
    o += &table(
        "Mécanisme|Périmètre|Signal|Décision",
        &[
            "Circuit breaker|Pod appelant × backend|r~503 breaker-open|Inspecter les slots et les flux longs",
            "Éjection|Vue locale du proxy|a~Endpoint retiré|Contrôler la cause et la réintégration",
            "Limite API|API interne du contrôleur|b~429 de contrôle|Vérifier les pulls et les rafales",
            "Quota métier|Route · proposition|n~429 futur|Définir portée, fenêtre et rafale",
        ],
    );
    o += "</div>";
    o
}
fn page() -> String {
    let titles = [
        "Carte des flux",
        "Couverture des mocks",
        "Contrôleur",
        "Gateway & routes",
        "Protections",
    ];
    let mut css = String::from(STYLE);
    let mut inputs = String::new();
    let mut nav = String::new();
    let mut views = String::new();
    for (i, t) in titles.iter().enumerate() {
        let checked = if i == 0 { "checked" } else { "" };
        write!(inputs, "<input id='v{i}' type=radio name=view {checked}>").unwrap();
        write!(nav, "<label for='v{i}'>{t}</label>").unwrap();
        write!(css,"#v{i}:checked~main #view{i}{{display:block}}#v{i}:checked~header [for=v{i}]{{color:white;border-bottom:4px solid #54dfbf}}").unwrap();
        write!(views,"<article id='view{i}'><div class=between><h1>{t}</h1><span class=ey>DEV-EU &nbsp; / &nbsp; SHOP &nbsp; · &nbsp; 14 H 30 UTC</span></div>").unwrap();
        if i == 0 {
            views += "<div class='between info'><div class=switch>";
            for (j, s) in SCENARIOS.iter().enumerate() {
                write!(
                    inputs,
                    "<input id='s{j}' type=radio name=state {}>",
                    if j == 0 { "checked" } else { "" }
                )
                .unwrap();
                write!(css,"#s{j}:checked~main .state{j}{{display:block}}#s{j}:checked~main [for=s{j}]{{background:white;color:#006e66}}").unwrap();
                write!(views, "<label for='s{j}'>{}</label>", s.title()).unwrap();
            }
            views += "</div><label class=pause for=pause>Animation · pause / reprise</label></div>";
            for (j, s) in SCENARIOS.iter().enumerate() {
                views += &scenario(j, *s);
            }
        } else {
            let body = match i {
                1 => inventory(),
                2 => controller(),
                3 => gateway(),
                _ => protection(),
            };
            views += &body;
        }
        views += "</article>";
    }
    format!(
        "<!doctype html><html lang='fr'><meta charset='utf-8'><title>Mimic · Console de supervision</title><style>{css}</style>{inputs}<input type=checkbox id=pause><header><b><i>〽</i> mimic</b><nav>{nav}</nav><div class=end>{}</div></header><main>{views}<div class=foot>CONCEPT PRODUIT · États illustratifs indépendants · Aucun accès au cluster · Généré en Rust · Les fonctions proposées restent à instrumenter.</div></main></html>",
        tag("v", "Simulation")
    )
}
fn main() {
    println!("{}", page());
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn volume() {
        for s in SCENARIOS {
            if let Some((r, m, b)) = s.counts() {
                assert_eq!(r + m + b, 2400);
            }
        }
    }
    #[test]
    fn absent_is_not_zero() {
        assert_eq!(Lost.rates(), None);
        assert_eq!(Mock.rates(), Some((0, 0)));
    }
    #[test]
    fn cut_edges() {
        for s in [Breaker, Quota, Mock] {
            assert_eq!(s.counts().unwrap().0, 0);
        }
    }
    #[test]
    fn split() {
        assert_eq!(Partial.rates(), Some((32, 216)));
        assert_eq!(Partial.counts(), Some((600, 1800, 0)));
    }
    #[test]
    fn status_gateway() {
        assert!(gateway().contains("RefNotPermitted"));
        assert!(gateway().contains("Programmed"));
    }
    #[test]
    fn offline() {
        assert!(!page().contains("<script"));
        assert!(!page().contains("https://"));
    }
}
