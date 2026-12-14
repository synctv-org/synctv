use super::*;

fn format_socket_address(host: &str, port: u16) -> String {
    let host = host.trim();
    if host.starts_with('[') && host.ends_with(']') {
        format!("{host}:{port}")
    } else if host.parse::<std::net::Ipv6Addr>().is_ok() {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

impl AppConfig {
    /// Whether cross-replica cluster runtime is enabled.
    ///
    /// `cluster.enabled` is the single source of truth for activating
    /// multi-replica coordination (leader election, cluster pub/sub,
    /// discovery, and other cross-node runtime services). Standalone
    /// deployments may still configure Redis for caching and other
    /// non-cluster features.
    #[must_use]
    pub const fn cluster_runtime_enabled(&self) -> bool {
        self.cluster.enabled
    }

    /// Get unified API address
    #[must_use]
    pub fn api_address(&self) -> String {
        format_socket_address(&self.server.host, self.server.port)
    }

    /// Get the RTMP listener address.
    #[must_use]
    pub fn livestream_address(&self) -> String {
        format_socket_address(&self.server.host, self.livestream.rtmp_port)
    }

    /// Get the SRT listener address.
    #[must_use]
    pub fn srt_address(&self) -> String {
        format_socket_address(&self.server.host, self.livestream.srt.port)
    }

    /// The configuration of the SRT listener, when SRT is on.
    #[must_use]
    pub fn srt_server_config(&self) -> Option<synctv_xiu::srt::config::SrtConfig> {
        self.livestream.srt.enabled.then(|| {
            let host = self.server.host.trim();
            synctv_xiu::srt::config::SrtConfig {
                bind: host.to_string(),
                port: self.livestream.srt.port,
                latency_ms: self.livestream.srt.latency_ms,
                passphrase: self.livestream.srt.passphrase.clone(),
                ..synctv_xiu::srt::config::SrtConfig::default()
            }
        })
    }

    /// Get dedicated metrics address.
    #[must_use]
    pub fn metrics_address(&self) -> String {
        format_socket_address(&self.metrics.host, self.metrics.port)
    }

    #[must_use]
    pub fn health_address(&self) -> String {
        format_socket_address(&self.health.host, self.health.port)
    }

    #[must_use]
    pub fn cluster_address(&self) -> String {
        format_socket_address(&self.cluster.host, self.cluster.port)
    }

    #[must_use]
    pub fn advertise_cluster_address(&self) -> String {
        let host = if self.cluster.advertise_host.trim().is_empty() {
            self.advertise_host()
        } else {
            self.cluster.advertise_host.clone()
        };
        let port = if self.cluster.advertise_port == 0 {
            self.cluster.port
        } else {
            self.cluster.advertise_port
        };
        format_socket_address(&host, port)
    }

    /// Get the dedicated management endpoint used by local/operational CLI commands.
    #[must_use]
    pub fn management_endpoint(&self) -> String {
        match self.management.transport {
            ManagementTransport::Tcp => format!("http://127.0.0.1:{}", self.management.port),
            ManagementTransport::Unix => format!("unix://{}", self.management.unix_socket_path),
        }
    }

    /// Get the management listener target for logs and binding.
    #[must_use]
    pub fn management_bind_target(&self) -> String {
        match self.management.transport {
            ManagementTransport::Tcp => format!("127.0.0.1:{}", self.management.port),
            ManagementTransport::Unix => self.management.unix_socket_path.clone(),
        }
    }

    /// Resolve the advertise host for cluster node registration.
    ///
    /// Priority: `server.advertise_host` initialization value > system hostname
    /// > `server.host`. This address must be routable from other nodes in
    /// > distributed mode.
    #[must_use]
    pub fn advertise_host(&self) -> String {
        if !self.server.advertise_host.is_empty() {
            return self.server.advertise_host.clone();
        }

        hostname::get()
            .ok()
            .and_then(|h| h.into_string().ok())
            .unwrap_or_else(|| self.server.host.clone())
    }

    fn local_publish_host(&self) -> String {
        let host = match self.server.host.trim() {
            "" | "0.0.0.0" => "127.0.0.1".to_string(),
            "::" | "[::]" => "::1".to_string(),
            host => host.to_string(),
        };

        if host.contains(':') && !host.starts_with('[') {
            format!("[{host}]")
        } else {
            host
        }
    }

    /// Get the public API address advertised by livestream metadata.
    #[must_use]
    pub fn advertise_api_address(&self) -> String {
        format_socket_address(&self.advertise_host(), self.server.port)
    }

    /// Public RTMP host for publisher-facing URLs.
    #[must_use]
    pub fn public_rtmp_host(&self) -> String {
        if !self.livestream.public_rtmp_host.is_empty() {
            return self.livestream.public_rtmp_host.clone();
        }

        self.local_publish_host()
    }

    /// Public SRT host for publisher-facing URLs.
    #[must_use]
    pub fn public_srt_host(&self) -> String {
        if !self.livestream.srt.public_host.is_empty() {
            return self.livestream.srt.public_host.clone();
        }

        self.public_rtmp_host()
    }
}
