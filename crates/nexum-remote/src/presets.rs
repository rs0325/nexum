//! フォーク境界 #2 (`presets/clouds/*.toml`) のクラウド接続プリセットローダと安全な `argv` ビルダー。
//!
//! - シェル展開（`sh -c` / `cmd /C`）を一切使用せず、プレースホルダ正規表現検証済みの `Vec<String>` として構築する。
//! - 先頭 `-` による CLI 引数インジェクションや制御文字・シェルメタ文字を厳格に拒否する。

use std::collections::BTreeMap;
use std::env;
use std::path::Path;
use std::sync::OnceLock;

use nexum_contracts::{
    AuthLayer, CloudPresetDescriptor, CloudPresetProfile, ErrorCode, RemoteTransportKind,
};
use nexum_core::driver::DriverError;
use regex::Regex;
use serde::Deserialize;

const GCP_IAP_TOML: &str = include_str!("../../../presets/clouds/gcp-iap.toml");
const AWS_SSM_TOML: &str = include_str!("../../../presets/clouds/aws-ssm.toml");
const COLAB_ENTERPRISE_TOML: &str = include_str!("../../../presets/clouds/colab-enterprise.toml");

/// `presets/clouds/*.toml` の個別プロファイル定義。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RawCloudPresetProfile {
    pub profile_id: String,
    pub display_name: String,
    pub transport: RemoteTransportKind,
    pub supports_sftp: bool,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub required_params: Vec<String>,
    #[serde(default)]
    pub default_port: Option<u16>,
    #[serde(default)]
    pub jupyter_remote_host: Option<String>,
    #[serde(default)]
    pub jupyter_remote_port: Option<u16>,
}

/// `presets/clouds/*.toml` のトップレベル定義。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RawCloudPreset {
    pub preset_id: String,
    pub display_name: String,
    pub description: String,
    #[serde(default)]
    pub transport_mode: Option<String>,
    pub auth_layer: AuthLayer,
    #[serde(default)]
    pub supports_sftp: bool,
    #[serde(default)]
    pub required_binaries: Vec<String>,
    #[serde(default)]
    pub unsupported_notice_i18n_key: Option<String>,
    #[serde(default)]
    pub profiles: Vec<RawCloudPresetProfile>,
}

/// 検証済み・シェル非経由の外部コマンド起動仕様。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedCommandSpec {
    pub program: String,
    pub args: Vec<String>,
}

/// クラウド接続プリセットレジストリ。
#[derive(Debug, Clone)]
pub struct CloudPresetRegistry {
    presets: Vec<RawCloudPreset>,
}

impl Default for CloudPresetRegistry {
    fn default() -> Self {
        Self::builtin()
    }
}

impl CloudPresetRegistry {
    /// 同梱の `presets/clouds/*.toml` を読み込んでレジストリを構築する。
    pub fn builtin() -> Self {
        let presets = [GCP_IAP_TOML, AWS_SSM_TOML, COLAB_ENTERPRISE_TOML]
            .into_iter()
            .map(|raw| {
                toml::from_str::<RawCloudPreset>(raw)
                    .expect("embedded presets/clouds/*.toml must be valid TOML")
            })
            .collect();
        Self { presets }
    }

    /// 追加プリセットを登録する（フォーク境界 #3 拡張用）。
    pub fn register_preset(&mut self, preset: RawCloudPreset) {
        if let Some(existing) = self
            .presets
            .iter_mut()
            .find(|p| p.preset_id == preset.preset_id)
        {
            *existing = preset;
        } else {
            self.presets.push(preset);
        }
    }

    /// 登録済み全プリセットの raw 定義を返す。
    pub fn raw_presets(&self) -> &[RawCloudPreset] {
        &self.presets
    }

    /// RPC (`remote.preset.list`) 向けにバイナリ利用可否を検査した記述子一覧を返す。
    pub fn list_descriptors(&self) -> Vec<CloudPresetDescriptor> {
        self.presets
            .iter()
            .map(|preset| {
                let missing_binaries: Vec<String> = preset
                    .required_binaries
                    .iter()
                    .filter(|bin| !is_binary_available(bin))
                    .cloned()
                    .collect();
                let available = missing_binaries.is_empty();
                let profiles = preset
                    .profiles
                    .iter()
                    .map(|p| CloudPresetProfile {
                        profile_id: p.profile_id.clone(),
                        display_name: p.display_name.clone(),
                        transport: p.transport,
                        supports_sftp: p.supports_sftp,
                        command: p.command.clone(),
                        args_template: p.args.clone(),
                        required_params: p.required_params.clone(),
                        default_port: p.default_port,
                    })
                    .collect();

                CloudPresetDescriptor {
                    preset_id: preset.preset_id.clone(),
                    display_name: preset.display_name.clone(),
                    description: preset.description.clone(),
                    auth_layer: preset.auth_layer,
                    required_binaries: preset.required_binaries.clone(),
                    available,
                    missing_binaries,
                    profiles,
                    unsupported_notice_i18n_key: preset.unsupported_notice_i18n_key.clone(),
                }
            })
            .collect()
    }

    /// `profile_id` または `preset_id` + `transport` から対象プロファイルを解決する。
    pub fn find_profile(
        &self,
        preset_or_profile_id: Option<&str>,
        transport: RemoteTransportKind,
    ) -> Option<(&RawCloudPreset, &RawCloudPresetProfile)> {
        if let Some(id) = preset_or_profile_id {
            // 1. profile_id 完全一致かつ transport 一致を優先
            for preset in &self.presets {
                if let Some(profile) = preset
                    .profiles
                    .iter()
                    .find(|p| p.profile_id == id && p.transport == transport)
                {
                    return Some((preset, profile));
                }
            }
            // 2. preset_id 一致かつ transport 一致
            if let Some(preset) = self.presets.iter().find(|p| p.preset_id == id)
                && let Some(profile) = preset.profiles.iter().find(|p| p.transport == transport)
            {
                return Some((preset, profile));
            }
        }

        // 3. transport 種別から既定プロファイルを解決
        let default_profile_id = match transport {
            RemoteTransportKind::GcpIap => "gcp-iap",
            RemoteTransportKind::AwsSsmSsh => "aws-ssm-ssh",
            RemoteTransportKind::AwsSsmShell => "aws-ssm-shell",
            _ => return None,
        };
        for preset in &self.presets {
            if let Some(profile) = preset
                .profiles
                .iter()
                .find(|p| p.profile_id == default_profile_id)
            {
                return Some((preset, profile));
            }
        }
        None
    }

    /// 指定プロファイルとパラメータからシェル非経由の安全な `ResolvedCommandSpec` を構築する。
    pub fn build_command_spec(
        &self,
        preset_or_profile_id: Option<&str>,
        transport: RemoteTransportKind,
        params: &BTreeMap<String, String>,
        fallback_port: Option<u16>,
    ) -> Result<ResolvedCommandSpec, DriverError> {
        let (_, profile) = self
            .find_profile(preset_or_profile_id, transport)
            .ok_or_else(|| DriverError::Coded {
                code: ErrorCode::InvalidParams,
                message: format!(
                    "cloud preset profile not found for transport={transport:?}, id={preset_or_profile_id:?}"
                ),
            })?;

        build_profile_command_spec(profile, params, fallback_port)
    }
}

/// 個別プロファイルから検証済み `argv` を構築する。
pub fn build_profile_command_spec(
    profile: &RawCloudPresetProfile,
    params: &BTreeMap<String, String>,
    fallback_port: Option<u16>,
) -> Result<ResolvedCommandSpec, DriverError> {
    if profile.command.trim().is_empty() {
        return Err(DriverError::Coded {
            code: ErrorCode::InvalidParams,
            message: format!(
                "cloud preset profile '{}' does not define a tunnel command",
                profile.profile_id
            ),
        });
    }

    // 必須パラメータの欠落および安全性を検証
    for key in &profile.required_params {
        let value = params.get(key).ok_or_else(|| DriverError::Coded {
            code: ErrorCode::InvalidParams,
            message: format!(
                "missing required cloud parameter '{key}' for profile '{}'",
                profile.profile_id
            ),
        })?;
        validate_cloud_param(key, value)?;
    }

    // 渡された追加パラメータもすべて検証（port 含む）
    let mut validated: BTreeMap<String, String> = BTreeMap::new();
    for (key, value) in params {
        validate_cloud_param(key, value)?;
        validated.insert(key.clone(), value.clone());
    }

    // port プレースホルダの既定補完
    if !validated.contains_key("port") {
        let port = fallback_port.or(profile.default_port).unwrap_or(22);
        if port == 0 {
            return Err(DriverError::Coded {
                code: ErrorCode::InvalidParams,
                message: "cloud parameter 'port' must be in range 1..=65535".to_owned(),
            });
        }
        validated.insert("port".to_owned(), port.to_string());
    }

    let placeholder_re = placeholder_regex();
    let mut resolved_args = Vec::with_capacity(profile.args.len());
    for arg_template in &profile.args {
        let mut resolved = String::with_capacity(arg_template.len());
        let mut last_end = 0usize;
        for caps in placeholder_re.captures_iter(arg_template) {
            let full = caps.get(0).expect("capture group 0");
            let key = caps.get(1).expect("capture group 1").as_str();
            resolved.push_str(&arg_template[last_end..full.start()]);
            let value = validated.get(key).ok_or_else(|| DriverError::Coded {
                code: ErrorCode::InvalidParams,
                message: format!(
                    "unresolved placeholder '{{{key}}}' in profile '{}'",
                    profile.profile_id
                ),
            })?;
            resolved.push_str(value);
            last_end = full.end();
        }
        resolved.push_str(&arg_template[last_end..]);

        // 未展開の波括弧やヌルバイトが残っていないことを再確認
        if resolved.contains('{') || resolved.contains('}') || resolved.contains('\0') {
            return Err(DriverError::Coded {
                code: ErrorCode::InvalidParams,
                message: format!(
                    "invalid expanded argument in profile '{}'",
                    profile.profile_id
                ),
            });
        }
        resolved_args.push(resolved);
    }

    Ok(ResolvedCommandSpec {
        program: profile.command.clone(),
        args: resolved_args,
    })
}

/// クラウドプリセットパラメータの安全性を検証する。
///
/// - `port`: `1..=65535` の符号なし 16 ビット整数
/// - その他: `^[A-Za-z0-9._-]+$` かつ先頭 `-` を禁止（CLI オプション注入を構造的に防止）
pub fn validate_cloud_param(key: &str, value: &str) -> Result<(), DriverError> {
    if key == "port" {
        if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
            return Err(DriverError::Coded {
                code: ErrorCode::InvalidParams,
                message: "cloud parameter 'port' must be an unsigned integer in 1..=65535"
                    .to_owned(),
            });
        }
        let parsed: u16 = value.parse().map_err(|_| DriverError::Coded {
            code: ErrorCode::InvalidParams,
            message: "cloud parameter 'port' must be an integer in 1..=65535".to_owned(),
        })?;
        if parsed == 0 {
            return Err(DriverError::Coded {
                code: ErrorCode::InvalidParams,
                message: "cloud parameter 'port' must be in 1..=65535".to_owned(),
            });
        }
        return Ok(());
    }

    if value.is_empty() || value.len() > 256 {
        return Err(DriverError::Coded {
            code: ErrorCode::InvalidParams,
            message: format!("cloud parameter '{key}' must be 1..=256 characters"),
        });
    }
    if value.starts_with('-') {
        return Err(DriverError::Coded {
            code: ErrorCode::InvalidParams,
            message: format!(
                "cloud parameter '{key}' must not start with '-' (argument injection rejected)"
            ),
        });
    }
    if !safe_param_regex().is_match(value) {
        return Err(DriverError::Coded {
            code: ErrorCode::InvalidParams,
            message: format!("cloud parameter '{key}' contains forbidden characters"),
        });
    }
    Ok(())
}

/// `ProxyCommand` 用の直接 `argv` 配列を検証する（シェル展開なし）。
pub fn validate_proxy_command_argv(argv: &[String]) -> Result<ResolvedCommandSpec, DriverError> {
    if argv.is_empty() || argv[0].trim().is_empty() {
        return Err(DriverError::Coded {
            code: ErrorCode::InvalidParams,
            message: "proxy_command_argv must contain at least the executable path".to_owned(),
        });
    }
    for arg in argv {
        if arg.contains('\0') {
            return Err(DriverError::Coded {
                code: ErrorCode::InvalidParams,
                message: "proxy_command_argv must not contain NUL bytes".to_owned(),
            });
        }
    }
    Ok(ResolvedCommandSpec {
        program: argv[0].clone(),
        args: argv[1..].to_vec(),
    })
}

/// `PATH` 環境変数から外部バイナリの存在を副作用なしで検査する。
pub fn is_binary_available(binary: &str) -> bool {
    if binary.trim().is_empty() {
        return false;
    }
    let path = Path::new(binary);
    if path.components().count() > 1 {
        return path.is_file();
    }

    let Some(path_env) = env::var_os("PATH") else {
        return false;
    };

    #[cfg(target_os = "windows")]
    let exts: Vec<String> = env::var("PATHEXT")
        .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_owned())
        .split(';')
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase())
        .collect();

    for dir in env::split_paths(&path_env) {
        let candidate = dir.join(binary);
        if candidate.is_file() {
            return true;
        }
        #[cfg(target_os = "windows")]
        {
            for ext in &exts {
                let candidate_ext = dir.join(format!("{binary}{ext}"));
                if candidate_ext.is_file() {
                    return true;
                }
            }
        }
    }
    false
}

fn safe_param_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9._-]+$").expect("valid regex"))
}

fn placeholder_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\{([a-z0-9_]+)\}").expect("valid regex"))
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use nexum_core::brand::BrandConfig;

    use super::*;

    const UPSTREAM_BUNDLE_ID: &str = "dev.nexum.desktop";

    fn is_upstream_brand() -> bool {
        BrandConfig::load().bundle_identifier == UPSTREAM_BUNDLE_ID
    }

    #[test]
    fn 組み込みクラウドプリセットの構造不変条件を満たす() {
        let registry = CloudPresetRegistry::builtin();
        let descriptors = registry.list_descriptors();
        assert!(!descriptors.is_empty());

        let mut seen = HashSet::new();
        for desc in &descriptors {
            assert!(!desc.preset_id.trim().is_empty());
            assert!(
                seen.insert(desc.preset_id.as_str()),
                "duplicate cloud preset_id: {}",
                desc.preset_id
            );
            assert!(!desc.display_name.trim().is_empty());
            assert!(!desc.profiles.is_empty());
            for profile in &desc.profiles {
                assert!(!profile.profile_id.trim().is_empty());
                assert!(!profile.display_name.trim().is_empty());
                if profile.transport != RemoteTransportKind::DirectSsh {
                    assert!(!profile.command.trim().is_empty());
                }
            }
        }
    }

    #[test]
    fn 全3クラウドプリセットが正常にロードされメタデータを保持する() {
        if !is_upstream_brand() {
            return;
        }
        let registry = CloudPresetRegistry::builtin();
        let descriptors = registry.list_descriptors();
        assert_eq!(descriptors.len(), 3);

        let gcp = descriptors
            .iter()
            .find(|d| d.preset_id == "gcp-iap")
            .unwrap();
        assert_eq!(gcp.required_binaries, vec!["gcloud"]);
        assert_eq!(gcp.profiles.len(), 1);
        assert!(gcp.profiles[0].supports_sftp);

        let aws = descriptors
            .iter()
            .find(|d| d.preset_id == "aws-ssm")
            .unwrap();
        assert_eq!(aws.required_binaries, vec!["aws", "session-manager-plugin"]);
        assert_eq!(aws.profiles.len(), 2);
        assert!(
            aws.profiles
                .iter()
                .any(|p| p.profile_id == "aws-ssm-ssh" && p.supports_sftp)
        );
        assert!(
            aws.profiles
                .iter()
                .any(|p| p.profile_id == "aws-ssm-shell" && !p.supports_sftp)
        );

        let colab = descriptors
            .iter()
            .find(|d| d.preset_id == "colab-enterprise")
            .unwrap();
        assert_eq!(
            colab.unsupported_notice_i18n_key.as_deref(),
            Some("clouds.colabFreeUnsupported")
        );
        assert_eq!(colab.profiles.len(), 2);
    }

    #[test]
    fn gcp_iapとaws_ssmのargv展開が仕様通り完全一致する() {
        let registry = CloudPresetRegistry::builtin();
        if !is_upstream_brand() {
            assert!(!registry.list_descriptors().is_empty());
            return;
        }

        let mut gcp_params = BTreeMap::new();
        gcp_params.insert("instance".to_owned(), "gpu-vm-01".to_owned());
        gcp_params.insert("project".to_owned(), "my-gcp-project".to_owned());
        gcp_params.insert("zone".to_owned(), "asia-northeast1-a".to_owned());
        let spec = registry
            .build_command_spec(
                Some("gcp-iap"),
                RemoteTransportKind::GcpIap,
                &gcp_params,
                Some(22),
            )
            .unwrap();
        assert_eq!(spec.program, "gcloud");
        assert_eq!(
            spec.args,
            vec![
                "compute",
                "start-iap-tunnel",
                "gpu-vm-01",
                "22",
                "--listen-on-stdin",
                "--project=my-gcp-project",
                "--zone=asia-northeast1-a",
                "--verbosity=warning",
            ]
        );

        let mut ssm_params = BTreeMap::new();
        ssm_params.insert("instance_id".to_owned(), "i-0123456789abcdef0".to_owned());
        ssm_params.insert("region".to_owned(), "ap-northeast-1".to_owned());
        let ssm_ssh = registry
            .build_command_spec(
                Some("aws-ssm-ssh"),
                RemoteTransportKind::AwsSsmSsh,
                &ssm_params,
                Some(2222),
            )
            .unwrap();
        assert_eq!(ssm_ssh.program, "aws");
        assert_eq!(
            ssm_ssh.args,
            vec![
                "ssm",
                "start-session",
                "--target",
                "i-0123456789abcdef0",
                "--document-name",
                "AWS-StartSSHSession",
                "--parameters",
                "portNumber=2222",
                "--region",
                "ap-northeast-1",
            ]
        );
    }

    #[test]
    fn 引数インジェクションや先頭ハイフンと不正ポートを拒否する() {
        let registry = CloudPresetRegistry::builtin();
        if !is_upstream_brand() {
            assert!(!registry.list_descriptors().is_empty());
            return;
        }

        for bad_instance in [
            "-oProxyCommand=evil",
            "--flag",
            "vm;rm -rf /",
            "vm$(whoami)",
            "vm name",
            "vm\nnewline",
        ] {
            let mut params = BTreeMap::new();
            params.insert("instance".to_owned(), bad_instance.to_owned());
            params.insert("project".to_owned(), "proj-1".to_owned());
            params.insert("zone".to_owned(), "us-central1-a".to_owned());
            let err = registry
                .build_command_spec(
                    Some("gcp-iap"),
                    RemoteTransportKind::GcpIap,
                    &params,
                    Some(22),
                )
                .unwrap_err();
            assert_eq!(err.error_code(), ErrorCode::InvalidParams);
        }

        for bad_port in ["0", "+22", "-22", " 22", "70000"] {
            let mut params = BTreeMap::new();
            params.insert("instance".to_owned(), "vm-1".to_owned());
            params.insert("project".to_owned(), "proj-1".to_owned());
            params.insert("zone".to_owned(), "us-central1-a".to_owned());
            params.insert("port".to_owned(), bad_port.to_owned());
            assert_eq!(
                registry
                    .build_command_spec(Some("gcp-iap"), RemoteTransportKind::GcpIap, &params, None)
                    .unwrap_err()
                    .error_code(),
                ErrorCode::InvalidParams,
                "port '{bad_port}' must be rejected"
            );
        }

        // profile_id が一致しても transport が不一致なら別プロファイルへ誤解決しないこと
        let (_, matched) = registry
            .find_profile(Some("aws-ssm-ssh"), RemoteTransportKind::AwsSsmShell)
            .unwrap();
        assert_eq!(matched.transport, RemoteTransportKind::AwsSsmShell);
        assert_eq!(matched.profile_id, "aws-ssm-shell");
    }
}
