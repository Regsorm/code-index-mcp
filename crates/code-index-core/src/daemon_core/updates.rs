// Проверка стабильного выпуска на GitHub. Опрос ведёт только демон и только
// при `[daemon].check_for_updates = true`; serve читает итог через IPC.

use std::time::Duration;

use semver::Version;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::storage::Storage;

const API: &str = "https://api.github.com/repos/Regsorm/code-index-mcp/releases/latest";
pub(crate) const RELEASES: &str = "https://github.com/Regsorm/code-index-mcp/releases/tag";
const DATA_VERSION_MARKER: &str = "<!-- code-index-index-data-version: ";
const MAX_RESPONSE_BYTES: usize = 512 * 1024;

pub(crate) fn stable_release_version(text: &str) -> Option<Version> {
    Version::parse(text)
        .ok()
        .filter(|version| version.pre.is_empty())
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum UpdateStatus {
    #[default]
    Pending,
    UpToDate {
        checked_at: String,
    },
    Available {
        checked_at: String,
        latest_version: String,
        release_url: String,
        index_data_version: Option<u32>,
        raises_index_data_version: Option<bool>,
    },
    CheckFailed {
        checked_at: String,
    },
}

impl UpdateStatus {
    pub(crate) fn target_index_data_version(&self) -> Option<u32> {
        match self {
            Self::Available {
                index_data_version, ..
            } => *index_data_version,
            _ => None,
        }
    }
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    body: Option<String>,
}

fn data_version(body: &str) -> Option<u32> {
    let mut markers = body
        .lines()
        .filter_map(|line| line.trim().strip_prefix(DATA_VERSION_MARKER));
    let value = markers.next()?.strip_suffix(" -->")?.parse().ok()?;
    markers.next().is_none().then_some(value)
}

fn describe(
    release: Release,
    current: &Version,
    checked_at: String,
) -> anyhow::Result<UpdateStatus> {
    anyhow::ensure!(
        !release.draft && !release.prerelease,
        "expected a stable, public release"
    );
    let version = stable_release_version(
        release
            .tag_name
            .strip_prefix('v')
            .unwrap_or(&release.tag_name),
    )
    .ok_or_else(|| anyhow::anyhow!("expected a stable SemVer release tag"))?;
    if !version.cmp_precedence(current).is_gt() {
        return Ok(UpdateStatus::UpToDate { checked_at });
    }
    let index_data_version = release.body.as_deref().and_then(data_version);
    Ok(UpdateStatus::Available {
        checked_at,
        latest_version: version.to_string(),
        release_url: format!("{RELEASES}/{}", release.tag_name),
        index_data_version,
        raises_index_data_version: index_data_version
            .map(|data| data > Storage::INDEX_DATA_VERSION),
    })
}

async fn fetch(
    client: &reqwest::Client,
    current: &Version,
    checked_at: String,
) -> anyhow::Result<UpdateStatus> {
    let mut response = client
        .get(API)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .send()
        .await?
        .error_for_status()?;
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        anyhow::ensure!(
            chunk.len() <= MAX_RESPONSE_BYTES - body.len(),
            "release response too large"
        );
        body.extend_from_slice(&chunk);
    }
    describe(serde_json::from_slice(&body)?, current, checked_at)
}

pub(crate) async fn run(
    mut settings: watch::Receiver<Option<Duration>>,
    status: watch::Sender<Option<UpdateStatus>>,
) {
    let current =
        Version::parse(env!("CARGO_PKG_VERSION")).expect("Cargo package version is SemVer");
    let mut announced = None;
    loop {
        let interval = *settings.borrow_and_update();
        let Some(interval) = interval else {
            status.send_replace(None);
            announced = None;
            if settings.changed().await.is_err() {
                return;
            }
            continue;
        };

        let checked_at = jiff::Timestamp::now().to_string();
        let check = async {
            let client = reqwest::Client::builder()
                .user_agent(concat!("code-index/", env!("CARGO_PKG_VERSION")))
                .https_only(true)
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(10))
                .build()?;
            fetch(&client, &current, checked_at.clone()).await
        };
        let result = tokio::select! {
            result = check => result,
            changed = settings.changed() => {
                if changed.is_err() {
                    return;
                }
                continue;
            }
        };
        let update = result.unwrap_or_else(|error| {
            tracing::debug!("Не удалось проверить обновление code-index: {error}");
            UpdateStatus::CheckFailed { checked_at }
        });
        if let UpdateStatus::Available {
            latest_version,
            release_url,
            raises_index_data_version,
            ..
        } = &update
        {
            if announced.as_ref() != Some(latest_version) {
                tracing::info!(
                    version = %latest_version,
                    url = %release_url,
                    raises_index_data_version = ?raises_index_data_version,
                    "Доступно обновление code-index"
                );
                announced = Some(latest_version.clone());
            }
        }
        status.send_replace(Some(update));
        tokio::select! {
            _ = tokio::time::sleep(interval) => {}
            changed = settings.changed() => {
                if changed.is_err() {
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(tag_name: &str, body: &str) -> Release {
        Release {
            tag_name: tag_name.into(),
            draft: false,
            prerelease: false,
            body: Some(body.into()),
        }
    }

    #[test]
    fn stable_update_compares_release_precedence_even_with_build_metadata() {
        let current = Version::parse("1.21.0-rc.1").unwrap();
        let status = describe(release("v1.21.0+build.5", ""), &current, "now".into()).unwrap();
        assert!(matches!(status, UpdateStatus::Available { .. }));
        let current = Version::parse("1.21.0+build.4").unwrap();
        let status = describe(release("v1.21.0+build.5", ""), &current, "now".into()).unwrap();
        assert!(matches!(status, UpdateStatus::UpToDate { .. }));
    }

    #[test]
    fn compares_versions_and_only_uses_explicit_index_data_metadata() {
        let current = &Version::new(1, 9, 5);
        let target = Storage::INDEX_DATA_VERSION + 1;
        let body = format!("# Release\n{DATA_VERSION_MARKER}{target} -->");
        let newer = describe(release("v1.10.0", &body), current, "now".into()).unwrap();
        assert_eq!(newer.target_index_data_version(), Some(target));
        assert!(matches!(
            newer,
            UpdateStatus::Available {
                raises_index_data_version: Some(true),
                ..
            }
        ));
        let no_metadata =
            describe(release("v1.10.0", "Other notes"), current, "now".into()).unwrap();
        assert!(matches!(
            no_metadata,
            UpdateStatus::Available {
                raises_index_data_version: None,
                ..
            }
        ));
        let older = describe(release("v1.8.9", &body), current, "now".into()).unwrap();
        assert!(matches!(older, UpdateStatus::UpToDate { .. }));
        let same = describe(release("1.9.5", &body), current, "now".into()).unwrap();
        assert!(matches!(same, UpdateStatus::UpToDate { .. }));
        assert!(describe(release("v1.10.0-rc.1", &body), current, "now".into()).is_err());
        let unchanged = format!("{DATA_VERSION_MARKER}{} -->", Storage::INDEX_DATA_VERSION);
        assert!(matches!(
            describe(release("v1.10.0", &unchanged), current, "now".into()).unwrap(),
            UpdateStatus::Available {
                raises_index_data_version: Some(false),
                ..
            }
        ));
        assert_eq!(data_version(&format!("{body}\n{body}")), None);
    }
}
