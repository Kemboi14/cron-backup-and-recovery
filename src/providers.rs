//! Storage places as the dashboard offers them: what to ask, and which backend options follow.

use anyhow::{bail, Context, Result};
use serde::Serialize;
use std::collections::BTreeMap;

#[derive(Serialize)]
pub struct Field {
    pub key: &'static str,
    pub label: &'static str,
    /// Example, shown in the empty field.
    pub example: &'static str,
    pub help: &'static str,
    pub secret: bool,
    pub required: bool,
    /// Only used in the options of the provider, not an option by itself.
    pub helper: bool,
}

#[derive(Serialize)]
pub struct Provider {
    pub id: &'static str,
    pub name: &'static str,
    pub group: &'static str,
    #[serde(skip)]
    pub backend: &'static str,
    /// Where to get the values.
    pub steps: &'static [&'static str],
    pub fields: Vec<Field>,
    /// Options set for the user; `{key}` stands for the value of a field.
    #[serde(skip)]
    pub fixed: &'static [(&'static str, &'static str)],
    /// Buckets here can refuse deletion for a while (S3 Object Lock).
    pub lockable: bool,
}

const fn field(key: &'static str, label: &'static str, example: &'static str) -> Field {
    Field { key, label, example, help: "", secret: false, required: true, helper: false }
}

impl Field {
    const fn help(mut self, help: &'static str) -> Self {
        self.help = help;
        self
    }
    const fn secret(mut self) -> Self {
        self.secret = true;
        self
    }
    const fn optional(mut self) -> Self {
        self.required = false;
        self
    }
    const fn helper(mut self) -> Self {
        self.helper = true;
        self
    }
}

fn folder() -> Field {
    field("root", "Folder in it", "/cbr").optional().help("Leave empty to use the whole place for these backups.")
}

fn keys(id: &'static str, secret: &'static str) -> [Field; 2] {
    [field("access_key_id", id, ""), field("secret_access_key", secret, "").secret()]
}

const DISK: &str = "Disks and servers";
const S3: &str = "Buckets";
const MORE: &str = "More clouds";
const DRIVES: &str = "Personal cloud drives";

const OAUTH_STEPS: &[&str] = &[
    "This service has no simple keys: you register your own app with it once.",
    "Create an OAuth client in its developer console, with access to files.",
    "Get a refresh token for your account with it, for example with the tool rclone.",
];

pub fn all() -> Vec<Provider> {
    let s3 = |id, name, steps, fixed, lockable, mut fields: Vec<Field>, keys: [Field; 2]| {
        fields.extend(keys);
        fields.push(folder());
        Provider { id, name, group: S3, backend: "s3", steps, fields, fixed, lockable }
    };
    let bucket = || field("bucket", "Bucket", "my-backups");
    let region = |example, help| field("region", "Region", example).help(help);
    let other = |id, name, group, backend, steps, fields, fixed| Provider { id, name, group, backend, steps, fields, fixed, lockable: false };
    let oauth = |id, name| {
        other(id, name, DRIVES, id, OAUTH_STEPS, vec![
            field("client_id", "Client ID", ""), field("client_secret", "Client secret", "").secret(),
            field("refresh_token", "Refresh token", "").secret(), folder(),
        ], &[])
    };
    let mut list = vec![
        other("fs", "Disk, USB drive or NAS folder", DISK, "fs", &[
            "Connect the drive, or mount the shared folder of the NAS, first.",
            "Choose a folder that is on another disk than your own files.",
        ], vec![field("root", "Folder", if cfg!(windows) { "E:\\backups" } else { "/mnt/usb/backups" })], &[]),
        other("sftp", "Server over SSH (SFTP)", DISK, "sftp", &[
            "The server needs an account that you can reach with an SSH key.",
            "Connect to it once with `ssh` as the user that runs cbr, so that the server is known.",
        ], vec![
            field("endpoint", "Server", "ssh://backup@server.example.com:22"),
            field("root", "Folder on the server", "/srv/backups/cbr"),
            field("key", "SSH key file on this computer", "/root/.ssh/id_ed25519").optional(),
        ], &[]),
        other("webdav", "Nextcloud or WebDAV", DISK, "webdav", &[
            "In Nextcloud: Files, Settings (bottom left) shows the WebDAV address.",
            "Make an app password under Settings, Security. Do not use your normal password.",
        ], vec![
            field("endpoint", "Address", "https://cloud.example.com/remote.php/dav/files/me"),
            field("username", "User", ""), field("password", "App password", "").secret(), folder(),
        ], &[]),
        other("ftp", "FTP server", DISK, "ftp", &["Use ftps:// where the server allows it: plain FTP sends the password unprotected."], vec![
            field("endpoint", "Server", "ftps://ftp.example.com:21"),
            field("user", "User", ""), field("password", "Password", "").secret(), folder(),
        ], &[]),
        s3("b2", "Backblaze B2", &[
            "Create a private bucket. For ransomware protection, enable Object Lock while creating it.",
            "The bucket's page shows its endpoint. The region is the part after \"s3.\", such as eu-central-003.",
            "Under Application Keys, add a key for this bucket with read and write access, and allow listing all bucket names. The master key does not work here.",
            "Without Object Lock, set the lifecycle to \"Keep only the last version\", or you keep paying for deleted data.",
        ], &[("endpoint", "https://s3.{region}.backblazeb2.com")], true,
            vec![bucket(), region("eu-central-003", "From the bucket's endpoint.")], keys("Key ID", "Application key")),
        s3("aws", "Amazon S3", &[
            "Create a bucket with all public access blocked. Object Lock can protect it against ransomware.",
            "In IAM, make a user that can only list, read, write and delete in this bucket, and create an access key for it.",
        ], &[], true, vec![bucket(), region("eu-west-1", "")], keys("Access key ID", "Secret access key")),
        s3("r2", "Cloudflare R2", &[
            "Create a bucket under R2 Object Storage.",
            "Under Manage API tokens, create one with Object Read & Write for this bucket. It shows the keys once.",
            "The account ID is on the R2 overview page.",
        ], &[("endpoint", "https://{account}.r2.cloudflarestorage.com"), ("region", "auto")], false,
            vec![bucket(), field("account", "Account ID", "").helper()], keys("Access key ID", "Secret access key")),
        s3("wasabi", "Wasabi", &[
            "Create a bucket and note its region. Object Lock can protect it against ransomware.",
            "Create an access key for a user that may only use this bucket.",
            "Wasabi charges for data for a minimum time, also after it is deleted.",
        ], &[("endpoint", "https://s3.{region}.wasabisys.com")], true, vec![bucket(), region("eu-central-1", "")], keys("Access key", "Secret key")),
        s3("spaces", "DigitalOcean Spaces", &["Create a Spaces bucket, and a key limited to it."],
            &[("endpoint", "https://{region}.digitaloceanspaces.com")], false, vec![bucket(), region("fra1", "")], keys("Access key", "Secret key")),
        s3("hetzner", "Hetzner Object Storage", &["Create a bucket in the Hetzner console and generate S3 credentials."],
            &[("endpoint", "https://{region}.your-objectstorage.com")], true, vec![bucket(), region("fsn1", "")], keys("Access key", "Secret key")),
        s3("s3", "MinIO or other S3 storage", &["Create a bucket, and a key that can only use this bucket."], &[], true,
            vec![bucket(), field("endpoint", "Address", "https://minio.example.com:9000"), region("us-east-1", "Keep us-east-1 if you do not know it.")],
            keys("Access key", "Secret key")),
        other("gcs", "Google Cloud Storage", S3, "gcs", &[
            "Create a bucket, and a service account with the role Storage Object Admin on this bucket only.",
            "Add a JSON key to the service account and save the file on this computer, readable only by the user that runs cbr.",
        ], vec![bucket(), field("credential_path", "Key file on this computer", "/etc/cbr/gcs.json"), folder()], &[]),
        other("azblob", "Azure Blob Storage", S3, "azblob", &[
            "Create a storage account and a private container in it.",
            "Copy one of the account's access keys.",
        ], vec![
            field("container", "Container", "backups"), field("account_name", "Storage account", ""),
            field("account_key", "Access key", "").secret(), folder(),
        ], &[("endpoint", "https://{account_name}.blob.core.windows.net")]),
        other("azfile", "Azure Files", MORE, "azfile", &["Create a file share in a storage account, and copy an access key."], vec![
            field("share_name", "File share", "backups"), field("account_name", "Storage account", ""),
            field("account_key", "Access key", "").secret(), folder(),
        ], &[("endpoint", "https://{account_name}.file.core.windows.net")]),
        other("azdls", "Azure Data Lake Gen2", MORE, "azdls", &["Create a container in an account with hierarchical namespace, and copy an access key."], vec![
            field("filesystem", "Container", "backups"), field("account_name", "Storage account", ""),
            field("account_key", "Access key", "").secret(), folder(),
        ], &[("endpoint", "https://{account_name}.dfs.core.windows.net")]),
        other("oss", "Alibaba Cloud OSS", MORE, "oss", &["Create a private bucket and an AccessKey for it."], vec![
            bucket(), field("endpoint", "Endpoint", "https://oss-eu-central-1.aliyuncs.com"),
            field("access_key_id", "AccessKey ID", ""), field("access_key_secret", "AccessKey secret", "").secret(), folder(),
        ], &[]),
        other("cos", "Tencent Cloud COS", MORE, "cos", &["Create a private bucket and an API key for it."], vec![
            bucket(), field("endpoint", "Endpoint", "https://cos.eu-frankfurt.myqcloud.com"),
            field("secret_id", "Secret ID", ""), field("secret_key", "Secret key", "").secret(), folder(),
        ], &[]),
        other("obs", "Huawei Cloud OBS", MORE, "obs", &["Create a private bucket and an access key for it."], vec![
            bucket(), field("endpoint", "Endpoint", "https://obs.eu-west-101.myhuaweicloud.eu"),
            field("access_key_id", "Access key ID", ""), field("secret_access_key", "Secret access key", "").secret(), folder(),
        ], &[]),
        other("koofr", "Koofr", DRIVES, "koofr", &["Make an app password under Preferences, Password."], vec![
            field("email", "E-mail address of the account", ""), field("password", "App password", "").secret(), folder(),
        ], &[("endpoint", "https://api.koofr.net/")]),
        other("pcloud", "pCloud", DRIVES, "pcloud", &["Accounts in Europe use https://eapi.pcloud.com, all others https://api.pcloud.com."], vec![
            field("endpoint", "Address", "https://eapi.pcloud.com"), field("username", "User", ""),
            field("password", "Password", "").secret(), folder(),
        ], &[]),
        other("seafile", "Seafile", DRIVES, "seafile", &["Create a library for the backups. Encrypted libraries do not work."], vec![
            field("endpoint", "Address", "https://seafile.example.com"), field("repo_name", "Library", "backups"),
            field("username", "User", ""), field("password", "Password", "").secret(), folder(),
        ], &[]),
        other("yandex_disk", "Yandex Disk", DRIVES, "yandex_disk", OAUTH_STEPS, vec![field("access_token", "Access token", "").secret(), folder()], &[]),
    ];
    list.extend([oauth("gdrive", "Google Drive"), oauth("onedrive", "OneDrive"), oauth("dropbox", "Dropbox")]);
    list
}

/// Backend and options from the filled-in form.
pub fn options(id: &str, values: &BTreeMap<String, String>, locked: bool) -> Result<(&'static str, BTreeMap<String, String>)> {
    let provider = all().into_iter().find(|p| p.id == id).with_context(|| format!("unknown kind of storage '{id}'"))?;
    if let Some(k) = values.keys().find(|k| !provider.fields.iter().any(|f| f.key == **k)) {
        bail!("{} has no setting '{k}'", provider.name);
    }
    let mut out = BTreeMap::new();
    for f in &provider.fields {
        let v = values.get(f.key).map(|v| v.trim()).unwrap_or_default();
        if v.is_empty() {
            if f.required {
                bail!("{} is missing", f.label);
            }
            continue;
        }
        if v.contains("${") || v.contains(['\n', '\r', '\0']) {
            bail!("{} contains characters that are not allowed here", f.label);
        }
        if !f.helper {
            out.insert(f.key.to_string(), v.to_string());
        }
    }
    for (key, template) in provider.fixed {
        let mut text = template.to_string();
        for f in &provider.fields {
            let place = format!("{{{}}}", f.key);
            if text.contains(&place) {
                let v = values.get(f.key).map(|v| v.trim()).unwrap_or_default();
                // It becomes part of a host name.
                if !v.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
                    bail!("{} may only have letters, digits and dashes", f.label);
                }
                text = text.replace(&place, v);
            }
        }
        out.insert(key.to_string(), text);
    }
    if locked {
        if !provider.lockable {
            bail!("{} has no object lock that cbr can use", provider.name);
        }
        // Buckets with a lock refuse uploads without a checksum.
        out.insert("checksum_algorithm".into(), "crc32c".into());
        out.insert("enable_versioning".into(), "true".into());
    }
    Ok((provider.backend, out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RepoConfig;

    #[test]
    fn every_provider_makes_a_valid_backend() {
        for p in all() {
            let values = p.fields.iter().map(|f| {
                let v = match (f.key, f.example) {
                    ("account_key", _) => "a2V5",
                    (_, "") => "value",
                    (_, e) => e,
                };
                (f.key.to_string(), v.to_string())
            });
            let (backend, options) = options(p.id, &values.collect(), p.lockable).unwrap_or_else(|e| panic!("{}: {e:#}", p.id));
            assert!(options.values().all(|v| !v.contains('{')), "{}: {options:?}", p.id);
            let rc = RepoConfig { backend: backend.into(), options, ..Default::default() };
            crate::storage::check_config(&rc).unwrap_or_else(|e| panic!("{}: {e:#}", p.id));
        }
    }

    #[test]
    fn refuses_bad_values() {
        let v = |pairs: &[(&str, &str)]| pairs.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
        assert!(options("fs", &v(&[]), false).is_err());
        assert!(options("fs", &v(&[("root", "/x"), ("atomic_write_dir", "/y")]), false).is_err());
        assert!(options("fs", &v(&[("root", "${file:/etc/shadow}")]), false).is_err());
        let r2 = [("bucket", "b"), ("account", "evil.example/"), ("access_key_id", "a"), ("secret_access_key", "s")];
        assert!(options("r2", &v(&r2), false).is_err());
    }
}
