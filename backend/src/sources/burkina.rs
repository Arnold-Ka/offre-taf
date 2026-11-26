//! Recruitment notices published directly on Burkina Faso employers' websites.
//! Most Burkinabè companies and institutions publish "avis de recrutement" as
//! WordPress posts, so a single connector reads `/wp-json/wp/v2/posts` on each
//! registered site, keeps recent IT recruitment notices and links to the post.

use super::classify::{html_to_text, is_it_role, phrase_matches, words, work_mode_from_text};
use super::CollectedJob;
use chrono::{DateTime, Duration as ChronoDuration, NaiveDateTime, Utc};
use serde::Deserialize;
use std::collections::HashSet;

pub struct EmployerSite {
    pub company: &'static str,
    pub base_url: &'static str,
    pub location: &'static str,
    /// Media sites relay communiqués from many employers: the company name is
    /// then read from the post title ("Communiqué | IPADEV : Avis de recrutement…").
    pub relays_employers: bool,
}

const fn site(company: &'static str, base_url: &'static str) -> EmployerSite {
    EmployerSite {
        company,
        base_url,
        location: "Ouagadougou, Burkina Faso",
        relays_employers: false,
    }
}

/// WordPress sites verified to expose their posts API. Append new employers here.
pub const SITES: &[EmployerSite] = &[
    site("SONABEL", "https://www.sonabel.bf"),
    site("Coris Bank International Burkina", "https://burkina.coris.bank"),
    site("Coris Assurances", "https://www.coris-assurances.com"),
    site("Moov Africa Burkina", "https://moov-africa.bf"),
    site("Telecel Faso", "https://www.telecelfaso.bf"),
    site("ANPTIC", "https://www.anptic.gov.bf"),
    site("Institut 2iE", "https://www.2ie-edu.org"),
    site("CILSS", "https://www.cilss.int"),
    site("ARCEP Burkina", "https://www.arcep.bf"),
    EmployerSite {
        company: "Burkina24 · communiqués",
        base_url: "https://burkina24.com",
        location: "Burkina Faso",
        relays_employers: true,
    },
];

/// Employers whose careers page uses the "WP Job Openings" plugin: vacancies are
/// served at `/wp-json/wp/v2/awsm_job_openings`, with location and category as
/// `job-location-<slug>` / `job-category-<slug>` entries of `class_list`.
pub struct JobBoard {
    pub company: &'static str,
    pub base_url: &'static str,
    /// Category slugs that are IT roles even when the title alone is ambiguous
    /// (e.g. "Architecte" in an IT services company).
    pub it_categories: &'static [&'static str],
}

/// Verified to answer `/wp-json/wp/v2/awsm_job_openings`. Append new employers here.
pub const JOB_BOARDS: &[JobBoard] = &[JobBoard {
    company: "Agitex",
    base_url: "https://agitex.fr",
    it_categories: &["developpeur", "experts-technique"],
}];

const SEARCH_TERMS: &[&str] =&["recrut", "recruit", "vacance de poste", "offre d'emploi"];
const MAX_AGE_DAYS: i64 = 120;

#[derive(Deserialize)]
struct WpPost {
    link: String,
    #[serde(default)]
    date: Option<String>,
    title: WpRendered,
    #[serde(default)]
    content: Option<WpRendered>,
}

#[derive(Deserialize)]
struct WpRendered {
    #[serde(default)]
    rendered: String,
}

#[derive(Deserialize)]
struct JobOpening {
    link: String,
    #[serde(default)]
    date: Option<String>,
    title: WpRendered,
    #[serde(default)]
    content: Option<WpRendered>,
    #[serde(default)]
    class_list: Vec<String>,
}

pub async fn employer_sites(client: &reqwest::Client) -> Result<Vec<CollectedJob>, reqwest::Error> {
    let mut jobs = Vec::new();
    let mut failures = 0;
    let mut last_error = None;
    for site in SITES {
        match site_jobs(client, site).await {
            Ok(mut found) => jobs.append(&mut found),
            Err(error) => {
                tracing::warn!(%error, company = site.company, "employer website failed");
                failures += 1;
                last_error = Some(error);
            }
        }
    }
    for board in JOB_BOARDS {
        match job_board_jobs(client, board).await {
            Ok(mut found) => jobs.append(&mut found),
            Err(error) => {
                tracing::warn!(%error, company = board.company, "employer job board failed");
                failures += 1;
                last_error = Some(error);
            }
        }
    }
    match last_error {
        Some(error) if failures == SITES.len() + JOB_BOARDS.len() => Err(error),
        _ => Ok(jobs),
    }
}

async fn job_board_jobs(
    client: &reqwest::Client,
    board: &JobBoard,
) -> Result<Vec<CollectedJob>, reqwest::Error> {
    let openings = client
        .get(format!("{}/wp-json/wp/v2/awsm_job_openings", board.base_url))
        .query(&[
            ("per_page", "100"),
            ("_fields", "date,link,title,content,class_list"),
        ])
        .send()
        .await?
        .error_for_status()?
        .json::<Vec<JobOpening>>()
        .await?;
    Ok(openings
        .into_iter()
        .filter_map(|opening| opening_to_job(board, opening))
        .collect())
}

/// Turns a `class_list` slug ("burkina-faso") into a label ("Burkina Faso").
fn slug_label(slug: &str) -> String {
    slug.split('-')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            chars
                .next()
                .map(|first| first.to_uppercase().chain(chars).collect::<String>())
                .unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Keeps IT openings located in Burkina Faso. The plugin unlists closed
/// openings itself, so (unlike news posts) there is no age limit.
fn opening_to_job(board: &JobBoard, opening: JobOpening) -> Option<CollectedJob> {
    let slugs = |prefix: &str| {
        opening
            .class_list
            .iter()
            .filter_map(|class| class.strip_prefix(prefix))
            .collect::<Vec<_>>()
    };
    let locations = slugs("job-location-");
    if !locations.iter().any(|slug| slug.contains("burkina")) {
        return None;
    }
    let title = html_to_text(&opening.title.rendered);
    let it_category = slugs("job-category-")
        .iter()
        .any(|slug| board.it_categories.contains(slug));
    if !is_it_role(&title) && !it_category {
        return None;
    }
    let content = opening
        .content
        .map(|content| html_to_text(&content.rendered))
        .unwrap_or_default();
    let location = locations
        .iter()
        .map(|slug| slug_label(slug))
        .collect::<Vec<_>>()
        .join(", ");
    Some(CollectedJob {
        work_mode: work_mode_from_text(&format!("{title} {content}")),
        contract_type: contract_from_text(&content),
        title,
        company: board.company.to_owned(),
        location: Some(location),
        eligibility_confidence: String::new(),
        description: content,
        source_url: opening.link,
        source_name: format!("{} · site officiel", board.company),
        posted_at: opening.date.as_deref().and_then(parse_wp_date),
    })
}

async fn site_jobs(
    client: &reqwest::Client,
    site: &EmployerSite,
) -> Result<Vec<CollectedJob>, reqwest::Error> {
    let after = (Utc::now() - ChronoDuration::days(MAX_AGE_DAYS))
        .format("%Y-%m-%dT%H:%M:%S")
        .to_string();
    let mut seen = HashSet::new();
    let mut jobs = Vec::new();
    for term in SEARCH_TERMS {
        let posts = client
            .get(format!("{}/wp-json/wp/v2/posts", site.base_url))
            .query(&[
                ("search", *term),
                ("per_page", "50"),
                ("after", after.as_str()),
                ("_fields", "date,link,title,content"),
            ])
            .send()
            .await?
            .error_for_status()?
            .json::<Vec<WpPost>>()
            .await?;
        for post in posts {
            if seen.insert(post.link.clone()) {
                if let Some(job) = notice_to_job(site, post) {
                    jobs.push(job);
                }
            }
        }
    }
    Ok(jobs)
}

/// Words that mark results, admissions or scholarships rather than open positions.
const NOT_A_VACANCY: &[&str] = &[
    "admis",
    "admission",
    "resultat",
    "resultats",
    "liste",
    "bourse",
    "bourses",
    "doctorant",
    "doctorants",
    "convocation",
    "accueil",
    "preselection",
    "report",
];

const RECRUITMENT_WORDS: &[&str] = &[
    "recrutement",
    "recrute",
    "recrutons",
    "recruiting",
    "recruitment",
    "recruits",
    "vacance",
    "emploi",
    "candidature",
    "candidatures",
    "poste",
    "postes",
];

const GENERIC_WORDS: &[&str] = &[
    "avis", "de", "d", "du", "des", "un", "une", "la", "le", "l", "pour", "communique", "is",
    "a", "an", "the", "of", "offre", "appel", "a", "h", "f", "01", "02", "03", "n", "no",
];

/// Phrases that announce an actual opening (unlike "la réforme du recrutement").
const VACANCY_PHRASES: &[&str] = &[
    "avis de recrutement",
    "recrute",
    "recrutons",
    "recrutement d",
    "recrutement de",
    "recrutement des",
    "recrutement du",
    "is recruiting",
    "recruitment of",
    "vacance de poste",
    "vacances de poste",
    "offre d emploi",
    "offres d emploi",
    "appel a candidature",
    "appel a candidatures",
    "poste a pourvoir",
    "postes a pourvoir",
];

fn announces_vacancy(tokens: &[String]) -> bool {
    VACANCY_PHRASES
        .iter()
        .any(|phrase| phrase_matches(tokens, &words(phrase)))
}

fn notice_to_job(site: &EmployerSite, post: WpPost) -> Option<CollectedJob> {
    let title = html_to_text(&post.title.rendered);
    let tokens = words(&title);
    if tokens.iter().any(|token| NOT_A_VACANCY.contains(&token.as_str()))
        || !announces_vacancy(&tokens)
    {
        return None;
    }
    let content = post
        .content
        .map(|content| html_to_text(&content.rendered))
        .unwrap_or_default();
    // A generic title ("AVIS DE RECRUTEMENT") names the role at the top of the body.
    let generic_title = tokens.iter().all(|token| {
        RECRUITMENT_WORDS.contains(&token.as_str()) || GENERIC_WORDS.contains(&token.as_str())
    });
    let opening = content.chars().take(300).collect::<String>();
    if !is_it_role(&title) && !(generic_title && is_it_role(&opening)) {
        return None;
    }
    let posted_at = post.date.as_deref().and_then(parse_wp_date);
    if posted_at.is_some_and(|date| Utc::now() - date > ChronoDuration::days(MAX_AGE_DAYS)) {
        return None;
    }
    let company = if site.relays_employers {
        relayed_company(&title).unwrap_or_else(|| site.company.to_owned())
    } else {
        site.company.to_owned()
    };
    let display_title = title
        .trim_start_matches("Communiqué |")
        .trim_start_matches("Communiqué|")
        .trim()
        .to_owned();
    Some(CollectedJob {
        title: display_title,
        company,
        location: Some(site.location.to_owned()),
        work_mode: work_mode_from_text(&format!("{title} {opening}")),
        contract_type: contract_from_text(&content),
        eligibility_confidence: String::new(),
        description: content,
        source_url: post.link,
        source_name: format!("{} · site officiel", site.company),
        posted_at,
    })
}

fn relayed_company(title: &str) -> Option<String> {
    let rest = title.split_once('|').map(|(_, rest)| rest).unwrap_or(title);
    let (company, _) = rest.split_once(':')?;
    let company = company.trim();
    let lower = company.to_lowercase();
    (!company.is_empty() && company.chars().count() <= 60 && !lower.contains("recrut"))
        .then(|| company.to_owned())
}

fn contract_from_text(value: &str) -> String {
    let tokens = words(value);
    if tokens.iter().any(|token| token == "cdi") {
        "CDI".to_owned()
    } else if tokens.iter().any(|token| token == "cdd") {
        "CDD".to_owned()
    } else if tokens.iter().any(|token| token == "stage" || token == "stagiaire") {
        "Stage".to_owned()
    } else {
        String::new()
    }
}

fn parse_wp_date(value: &str) -> Option<DateTime<Utc>> {
    NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S")
        .map(|date| date.and_utc())
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn post(title: &str, content: &str) -> WpPost {
        WpPost {
            link: "https://example.bf/avis".to_owned(),
            date: Some(Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string()),
            title: WpRendered { rendered: title.to_owned() },
            content: Some(WpRendered { rendered: content.to_owned() }),
        }
    }

    #[test]
    fn keeps_it_recruitment_notices_only() {
        let site = &SITES[0];
        assert!(notice_to_job(site, post("Avis de recrutement d’un Ingénieur Systèmes et Réseaux", "")).is_some());
        assert!(notice_to_job(site, post("AVIS DE RECRUTEMENT", "<p>La société recrute un Développeur Java (CDI).</p>")).is_some());
        assert!(notice_to_job(site, post("DECISION D’ADMISSION AU TEST DE RECRUTEMENT D’UN INFORMATICIEN", "")).is_none());
        assert!(notice_to_job(site, post("Avis de recrutement d’un chef d’usine", "")).is_none());
        assert!(notice_to_job(site, post("Bénin : L’intelligence artificielle et le numérique au cœur de la réforme du recrutement dans la fonction publique", "")).is_none());
        assert!(notice_to_job(site, post("CBI Burkina is recruiting a Database Administrator", "")).is_some());
    }

    fn opening(title: &str, classes: &[&str]) -> JobOpening {
        JobOpening {
            link: "https://agitex.fr/offres-demploi/poste/".to_owned(),
            date: Some("2024-01-30T14:46:37".to_owned()),
            title: WpRendered { rendered: title.to_owned() },
            content: Some(WpRendered { rendered: "<p>Poste en CDI à Ouagadougou.</p>".to_owned() }),
            class_list: classes.iter().map(|class| (*class).to_owned()).collect(),
        }
    }

    #[test]
    fn job_board_keeps_burkina_it_openings() {
        let board = &JOB_BOARDS[0];
        let job = opening_to_job(
            board,
            opening("Architecte", &["job-category-experts-technique", "job-location-burkina-faso", "job-location-france"]),
        )
        .expect("IT category in Burkina is kept");
        assert_eq!(job.location.as_deref(), Some("Burkina Faso, France"));
        assert_eq!(job.contract_type, "CDI");
        assert!(opening_to_job(board, opening("Développeur full stack Java/Angular", &["job-location-burkina-faso"])).is_some());
        assert!(opening_to_job(board, opening("Développeur Java", &["job-location-france"])).is_none());
        assert!(opening_to_job(board, opening("Commercial", &["job-category-ventes", "job-location-burkina-faso"])).is_none());
    }

    #[test]
    fn media_communiques_name_the_employer() {
        assert_eq!(
            relayed_company("Communiqué | IPADEV : Avis de recrutement d’un informaticien"),
            Some("IPADEV".to_owned())
        );
    }
}
