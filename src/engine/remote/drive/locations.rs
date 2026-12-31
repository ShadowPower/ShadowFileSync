// FreeFileSync afs/gdrive.cpp::getStarredFolders and getFileState use
// one namespace for shared drives and starred folders, including folders
// shared by another account. A folder ID is not a drive corpus ID.
use super::*;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Location {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) drive_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Drives {
    drives: Vec<Location>,
    next_page_token: Option<String>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Stars {
    files: Vec<Location>,
    incomplete_search: bool,
    next_page_token: Option<String>,
}

impl Drive {
    fn pages<T: serde::de::DeserializeOwned>(
        &self,
        request: impl Fn() -> ureq::RequestBuilder<ureq::typestate::WithoutBody>,
        mut visit: impl FnMut(T) -> Result<Option<String>>,
    ) -> Result<()> {
        let mut token = None::<String>;
        let mut seen = HashSet::new();
        loop {
            let mut req = request().header("Authorization", self.auth.clone());
            if let Some(t) = token {
                ensure!(
                    !t.is_empty() && seen.insert(t.clone()),
                    "Drive 分页无效或重复"
                );
                req = req.query("pageToken", t);
            }
            let page = read_json_limited(read_response(req)?, 16 * 1024 * 1024)?;
            token = visit(page)?;
            if token.is_none() {
                return Ok(());
            }
        }
    }

    fn locations(&self) -> Result<Vec<Location>> {
        let mut locations = Vec::new();
        let mut drives = HashSet::new();
        self.pages(
            || {
                self.http
                    .get(format!("{}/drives", self.api))
                    .query("fields", "nextPageToken,drives(id,name)")
                    .query("pageSize", "100")
            },
            |page: Drives| {
                for mut item in page.drives {
                    valid_id(&item.id)?;
                    ensure!(drives.insert(item.id.clone()), "共享云端硬盘列表重复");
                    item.drive_id = Some(item.id.clone());
                    locations.push(item);
                }
                Ok(page.next_page_token)
            },
        )?;
        self.pages(
            || {
                self.http
                    .get(format!("{}/files", self.api))
                    .query("corpora", "allDrives")
                    .query("includeItemsFromAllDrives", "true")
                    .query("supportsAllDrives", "true")
                    .query("spaces", "drive")
                    .query("pageSize", "1000")
                    .query(
                        "q",
                        format!("starred and mimeType = '{FOLDER}' and not trashed"),
                    )
                    .query(
                        "fields",
                        "nextPageToken,incompleteSearch,files(id,name,driveId)",
                    )
            },
            |page: Stars| {
                ensure!(!page.incomplete_search, "Drive 星标文件夹搜索结果不完整");
                for mut item in page.files {
                    valid_id(&item.id)?;
                    if let Some(id) = &item.drive_id {
                        valid_id(id)?;
                        if !drives.contains(id) {
                            // Subfolder shared directly from a Shared Drive the user
                            // is not a top-level member of: query via user/allDrives
                            // instead of `corpora=drive&driveId=...`.
                            item.drive_id = None;
                        }
                    }
                    locations.push(item);
                }
                Ok(page.next_page_token)
            },
        )?;
        Ok(locations)
    }

    pub(super) fn location(&self, name: &str) -> Result<Location> {
        let mut matches = self
            .locations()?
            .into_iter()
            .filter(|item| item.name == name);
        let found = matches.next().context("找不到共享云端硬盘或星标文件夹")?;
        ensure!(
            matches.next().is_none(),
            "Drive 中有多个同名位置，请更改名称或取消重复星标"
        );
        Ok(found)
    }
}

impl Address {
    pub fn google_locations(&self, password: String) -> Result<Vec<String>> {
        ensure!(self.protocol == Protocol::Drive, "请选择 Google Drive");
        let mut primary = self.clone();
        primary.user = self.user.split(':').next().unwrap().to_owned();
        let use_saved = password.is_empty();
        let client = if use_saved {
            match primary.connect() {
                Ok(client) => client,
                Err(err) if self.user != primary.user => {
                    // Fall back to location-scoped credentials (manual token or
                    // legacy grant keyed under `self.key()`).
                    let token = self.password().map_err(|_| err)?;
                    match primary.connect_with(token) {
                        Ok(client) => client,
                        Err(e) if is_drive_401(&e) => {
                            if let Some(Credential::Google(grant)) = self.credential()
                                && let Ok(refreshed) = grant.lock_ok().force_refresh()
                            {
                                primary.connect_with(refreshed)?
                            } else {
                                return Err(e);
                            }
                        }
                        Err(e) => return Err(e),
                    }
                }
                Err(err) => return Err(err),
            }
        } else {
            primary.connect_with(password)?
        };
        let Client::Drive(mut drive) = client else {
            unreachable!()
        };
        let locations = match drive.locations() {
            Ok(locations) => locations,
            Err(err) if use_saved && is_drive_401(&err) => {
                if let Some(Credential::Google(grant)) =
                    primary.credential().or_else(|| self.credential())
                    && let Ok(refreshed) = grant.lock_ok().force_refresh()
                    && clean(&refreshed)
                    && let Ok(header) = bearer_header(&refreshed)
                {
                    drive.set_auth(header);
                    drive.locations()?
                } else {
                    return Err(err);
                }
            }
            Err(err) => return Err(err),
        };
        let mut names: Vec<_> = locations
            .into_iter()
            .map(|item| item.name)
            .filter(|name| valid_name(name) && !name.contains('|'))
            .collect();
        names.sort_unstable();
        let mut selectable = vec![String::new()];
        for group in names.chunk_by(|a, b| a == b) {
            if group.len() == 1 {
                selectable.push(group[0].clone());
            }
        }
        Ok(selectable)
    }
}

// Starred directories, user-visible paths and shared drive paths can
// name one folder. Compare IDs before any writer is allowed to run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::engine) struct DrivePath {
    id: String,
    ancestors: HashSet<String>,
    missing: PathBuf,
}
impl DrivePath {
    pub(in crate::engine) fn has_base(&self, base: &Self) -> bool {
        self.id == base.id
            && self.ancestors == base.ancestors
            && base.missing.as_os_str().is_empty()
    }
    pub(in crate::engine) fn overlaps(&self, other: &Self) -> bool {
        if self.id == other.id {
            return self.missing.as_os_str().is_empty()
                || other.missing.as_os_str().is_empty()
                || roots::overlap(&self.missing, &other.missing);
        }
        self.missing.as_os_str().is_empty() && other.ancestors.contains(&self.id)
            || other.missing.as_os_str().is_empty() && self.ancestors.contains(&other.id)
    }
}

impl Drive {
    pub(super) fn lineage(
        &self,
        folder: &str,
        missing: PathBuf,
        p: &Progress,
    ) -> Result<DrivePath> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Folder {
            id: String,
            mime_type: String,
            trashed: bool,
            #[serde(default)]
            parents: Vec<String>,
        }
        let mut current = self.directory_fresh(folder)?;
        let mut ancestors = HashSet::new();
        let mut first = None;
        loop {
            p.check()?;
            valid_id(&current)?;
            let request = self
                .resource_get(&current, format!("{}/files/{}", self.api, current))
                .query("supportsAllDrives", "true")
                .query("fields", "id,mimeType,trashed,parents");
            let item: Folder =
                super::read_json_limited(super::read_response(request)?, 1024 * 1024)?;
            valid_id(&item.id)?;
            ensure!(
                !item.trashed
                    && item.mime_type == FOLDER
                    && (current == "root" || current == item.id),
                "Drive 根目录或上级目录已改变"
            );
            ensure!(ancestors.insert(item.id.clone()), "Drive 上级目录形成循环");
            let id = first.get_or_insert(item.id);
            match item.parents.as_slice() {
                [] => {
                    return Ok(DrivePath {
                        id: id.clone(),
                        ancestors,
                        missing,
                    });
                }
                [parent] => current = parent.clone(),
                _ => bail!("Drive 目录有多个上级，无法确认位置"),
            }
        }
    }
}

impl Remote {
    pub(in crate::engine) fn drive_path(
        &self,
        folder: &str,
        missing: PathBuf,
        p: &Progress,
    ) -> Result<DrivePath> {
        self.with_retry(|client| {
            let Client::Drive(drive) = client else {
                bail!("此目录不在 Google Drive 上")
            };
            drive.lineage(folder, missing.clone(), p)
        })
    }
}
