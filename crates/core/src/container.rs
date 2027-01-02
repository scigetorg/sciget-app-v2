use std::collections::BTreeMap;

use crate::settings::CvmfsMode;

pub const LEGACY_SINGLE_USER_MAC: &str = "88:75:56:ef:3e:d6";
pub const LEGACY_PODMAN_SINGLE_USER_IP: &str = "10.88.0.10";
/// Environment variable carrying the Jupyter session token into the container.
pub const JUPYTER_TOKEN_ENV: &str = "JUPYTER_TOKEN";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainerEngine {
    Docker,
    Podman,
}

impl ContainerEngine {
    pub fn executable(self) -> &'static str {
        match self {
            Self::Docker => "docker",
            Self::Podman => "podman",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerLaunchPlan {
    pub engine: ContainerEngine,
    pub session_id: String,
    pub container_name: String,
    pub image: String,
    pub version: String,
    pub host_port: u16,
    pub home_volume: String,
    pub storage_host_path: String,
    pub storage_mount_name: String,
    pub extra_data_host_path: Option<String>,
    pub cvmfs_mode: CvmfsMode,
    pub shared_host: bool,
    pub user_key: String,
    pub host_uid: Option<u32>,
    pub host_gid: Option<u32>,
    pub jupyter_token: String,
    pub extra_env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerLaunchArgs {
    pub program: String,
    pub args: Vec<String>,
}

/// Sanitizes a host UID or Windows username to match `sciget-app`'s container naming rules.
pub fn resolve_container_name(base: &str, user_key: &str) -> String {
    let suffix: String = user_key
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(32)
        .collect();
    if suffix.is_empty() {
        base.to_owned()
    } else {
        format!("{base}-{suffix}")
    }
}

/// Deterministic locally administered unicast MAC address for shared-host MATLAB compatibility.
pub fn derive_mac_address(shared_host: bool, user_key: &str) -> String {
    if !shared_host {
        return LEGACY_SINGLE_USER_MAC.to_owned();
    }
    // FNV-1a 64-bit over user_key to produce a stable per-user locally administered unicast MAC.
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in user_key.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    let b0 = ((hash & 0xff) as u8 & 0xfe) | 0x02; // unicast + locally administered
    let b1 = ((hash >> 8) & 0xff) as u8;
    let b2 = ((hash >> 16) & 0xff) as u8;
    let b3 = ((hash >> 24) & 0xff) as u8;
    let b4 = ((hash >> 32) & 0xff) as u8;
    let b5 = ((hash >> 40) & 0xff) as u8;
    format!("{b0:02x}:{b1:02x}:{b2:02x}:{b3:02x}:{b4:02x}:{b5:02x}")
}

/// Builds a shell-free `Command` argument array enforcing `sciget-app`'s launch invariants:
/// all engine flags, labels, env vars, and mounts strictly precede the image; server args follow.
///
/// The Jupyter token is never part of the returned arguments. [`JUPYTER_TOKEN_ENV`] is passed by
/// name only, so the caller must set it in the engine process environment.
pub fn build_run_args(plan: &ContainerLaunchPlan) -> ContainerLaunchArgs {
    let mut args = vec![
        "run".to_owned(),
        "-d".to_owned(),
        "--rm".to_owned(),
        "--name".to_owned(),
        plan.container_name.clone(),
        "--label".to_owned(),
        "org.sciget.managed=true".to_owned(),
        "--label".to_owned(),
        format!("org.sciget.session={}", plan.session_id),
        "--label".to_owned(),
        format!("org.sciget.owner={}", plan.user_key),
        "-p".to_owned(),
        format!("127.0.0.1:{}:8888", plan.host_port),
        "--mac-address".to_owned(),
        derive_mac_address(plan.shared_host, &plan.user_key),
    ];

    if plan.engine == ContainerEngine::Podman && !plan.shared_host {
        args.push("--ip".to_owned());
        args.push(LEGACY_PODMAN_SINGLE_USER_IP.to_owned());
    }

    if plan.engine == ContainerEngine::Docker {
        args.push("--add-host".to_owned());
        args.push("host.docker.internal:host-gateway".to_owned());
    }

    // Named /home/jovyan volume + storage mount + optional /data share.
    args.push("-v".to_owned());
    args.push(format!("{}:/home/jovyan", plan.home_volume));
    args.push("-v".to_owned());
    args.push(format!(
        "{}:/{}",
        plan.storage_host_path, plan.storage_mount_name
    ));
    if let Some(ref data_dir) = plan.extra_data_host_path {
        args.push("-v".to_owned());
        args.push(format!("{data_dir}:/data"));
    }

    let cvmfs_disable = match plan.cvmfs_mode {
        CvmfsMode::Stream => "false",
        CvmfsMode::Download => "true",
    };

    let mut env = plan.extra_env.clone();
    env.insert("NEURODESKTOP_VERSION".to_owned(), plan.version.clone());
    env.insert("CVMFS_DISABLE".to_owned(), cvmfs_disable.to_owned());
    env.insert(
        "NEURODESK_STORAGE_MOUNT".to_owned(),
        plan.storage_mount_name.clone(),
    );
    env.insert("GRANT_SUDO".to_owned(), "yes".to_owned());
    // Passed by name below; an `extra_env` entry must not override the session token.
    env.remove(JUPYTER_TOKEN_ENV);
    if let Some(uid) = plan.host_uid {
        env.insert("NB_UID".to_owned(), uid.to_string());
    }
    if let Some(gid) = plan.host_gid {
        env.insert("NB_GID".to_owned(), gid.to_string());
    }

    for (k, v) in env {
        args.push("-e".to_owned());
        args.push(format!("{k}={v}"));
    }
    args.push("-e".to_owned());
    args.push(JUPYTER_TOKEN_ENV.to_owned());

    // Image comes AFTER all engine flags, env vars, and volume mounts.
    args.push(plan.image.clone());

    ContainerLaunchArgs {
        program: plan.engine.executable().to_owned(),
        args,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_plan(engine: ContainerEngine, shared_host: bool) -> ContainerLaunchPlan {
        ContainerLaunchPlan {
            engine,
            session_id: "sess-1".to_owned(),
            container_name: resolve_container_name("neurodesktop", "1000"),
            image: "docker.io/vnmd/neurodesktop:2026-09-23".to_owned(),
            version: "2026-09-23".to_owned(),
            host_port: 18888,
            home_volume: "neurodesk-home".to_owned(),
            storage_host_path: "/home/user/My Storage Folder".to_owned(),
            storage_mount_name: "neurodesktop-storage".to_owned(),
            extra_data_host_path: Some("/mnt/data with spaces".to_owned()),
            cvmfs_mode: CvmfsMode::Stream,
            shared_host,
            user_key: "1000".to_owned(),
            host_uid: Some(1000),
            host_gid: Some(1000),
            jupyter_token: "tok123".to_owned(),
            extra_env: BTreeMap::new(),
        }
    }

    #[test]
    fn flags_precede_image_and_preserve_spaces_without_shell_quoting() {
        let cmd = build_run_args(&sample_plan(ContainerEngine::Docker, false));
        assert_eq!(cmd.program, "docker");
        let img_idx = cmd
            .args
            .iter()
            .position(|a| a == "docker.io/vnmd/neurodesktop:2026-09-23")
            .unwrap();
        assert_eq!(img_idx, cmd.args.len() - 1);
        assert!(cmd
            .args
            .contains(&"/home/user/My Storage Folder:/neurodesktop-storage".to_owned()));
        assert!(cmd.args.contains(&"127.0.0.1:18888:8888".to_owned()));
        assert!(cmd.args.contains(&LEGACY_SINGLE_USER_MAC.to_owned()));
    }

    #[test]
    fn jupyter_token_is_passed_by_name_only() {
        for engine in [ContainerEngine::Docker, ContainerEngine::Podman] {
            let mut plan = sample_plan(engine, false);
            plan.extra_env
                .insert(JUPYTER_TOKEN_ENV.to_owned(), "from-extra-env".to_owned());
            let args = build_run_args(&plan).args;

            let name_idx = args.iter().position(|a| a == JUPYTER_TOKEN_ENV).unwrap();
            assert_eq!(args[name_idx - 1], "-e");
            assert!(name_idx < args.len() - 1, "env flags must precede the image");
            assert!(!args.iter().any(|a| a.contains("tok123")));
            assert!(!args.iter().any(|a| a.contains("from-extra-env")));
            assert!(!args.iter().any(|a| a.starts_with("JUPYTER_TOKEN=")));
        }
    }

    #[test]
    fn podman_single_user_sets_legacy_ip_and_shared_host_omits_it() {
        let single = build_run_args(&sample_plan(ContainerEngine::Podman, false));
        assert!(single.args.contains(&LEGACY_PODMAN_SINGLE_USER_IP.to_owned()));

        let shared = build_run_args(&sample_plan(ContainerEngine::Podman, true));
        assert!(!shared.args.contains(&LEGACY_PODMAN_SINGLE_USER_IP.to_owned()));
        assert!(!shared.args.contains(&LEGACY_SINGLE_USER_MAC.to_owned()));
    }
}
