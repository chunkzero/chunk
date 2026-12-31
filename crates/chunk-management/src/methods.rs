//! The calls the environment, gateways and the CLI make. Mutations that take a `request_id` leave choosing it to the
//! caller, so a retry can reuse it.

use crate::{Client, Error, Stream, v1};

macro_rules! unary {
    ($($(#[$doc:meta])* $name:ident: $service:literal / $method:literal ($request:ident) -> $response:ident;)*) => {
        impl Client {
            $(
                $(#[$doc])*
                ///
                /// # Errors
                /// The service's status, or a transport or protocol failure.
                pub async fn $name(&self, request: &v1::$request) -> Result<v1::$response, Error> {
                    self.unary(concat!("chunk.management.v1.", $service, "/", $method), request).await
                }
            )*
        }
    };
}

macro_rules! server_stream {
    ($($(#[$doc:meta])* $name:ident: $service:literal / $method:literal ($request:ident) -> $response:ident;)*) => {
        impl Client {
            $(
                $(#[$doc])*
                ///
                /// # Errors
                /// The service's status before the stream starts, or a transport failure.
                pub async fn $name(&self, request: &v1::$request) -> Result<Stream<v1::$response>, Error> {
                    self.server_stream(concat!("chunk.management.v1.", $service, "/", $method), request).await
                }
            )*
        }
    };
}

unary! {
    /// Starts a device login; the CLI shows its URL and polls.
    start_login: "AuthService" / "StartLogin" (StartLoginRequest) -> StartLoginResponse;
    /// Polls a device login until it is approved, denied or expired.
    poll_login: "AuthService" / "PollLogin" (PollLoginRequest) -> PollLoginResponse;
    get_current_principal:
        "AuthService" / "GetCurrentPrincipal" (GetCurrentPrincipalRequest) -> GetCurrentPrincipalResponse;
    revoke_token: "AuthService" / "RevokeToken" (RevokeTokenRequest) -> RevokeTokenResponse;

    create_project: "ProjectService" / "CreateProject" (CreateProjectRequest) -> CreateProjectResponse;
    list_projects: "ProjectService" / "ListProjects" (ListProjectsRequest) -> ListProjectsResponse;
    create_environment:
        "ProjectService" / "CreateEnvironment" (CreateEnvironmentRequest) -> CreateEnvironmentResponse;
    get_environment: "ProjectService" / "GetEnvironment" (GetEnvironmentRequest) -> GetEnvironmentResponse;
    list_environments: "ProjectService" / "ListEnvironments" (ListEnvironmentsRequest) -> ListEnvironmentsResponse;
    /// Starts deleting an environment, which finishes in the background; `get_environment` is not found once it has.
    delete_environment:
        "ProjectService" / "DeleteEnvironment" (DeleteEnvironmentRequest) -> DeleteEnvironmentResponse;
    /// Creates an environment from a snapshot of another. It starts without a deployment, and gets the release its
    /// restored data was serving once its core first attaches.
    fork_environment: "ProjectService" / "ForkEnvironment" (ForkEnvironmentRequest) -> ForkEnvironmentResponse;
    /// Lists the snapshots stored in an environment's log, newest first.
    list_snapshots: "ProjectService" / "ListSnapshots" (ListSnapshotsRequest) -> ListSnapshotsResponse;

    upload_release: "DeploymentService" / "UploadRelease" (UploadReleaseRequest) -> UploadReleaseResponse;
    complete_release_upload:
        "DeploymentService" / "CompleteReleaseUpload" (CompleteReleaseUploadRequest) -> CompleteReleaseUploadResponse;
    deploy: "DeploymentService" / "Deploy" (DeployRequest) -> DeployResponse;
    promote: "DeploymentService" / "Promote" (PromoteRequest) -> PromoteResponse;
    rollback: "DeploymentService" / "Rollback" (RollbackRequest) -> RollbackResponse;
    get_deployment: "DeploymentService" / "GetDeployment" (GetDeploymentRequest) -> GetDeploymentResponse;
    list_deployments: "DeploymentService" / "ListDeployments" (ListDeploymentsRequest) -> ListDeploymentsResponse;
    list_apps: "DeploymentService" / "ListApps" (ListAppsRequest) -> ListAppsResponse;

    /// Declares an asset revision and returns where to upload the blobs the project doesn't hold yet.
    upload_assets: "AssetService" / "UploadAssets" (UploadAssetsRequest) -> UploadAssetsResponse;
    /// Verifies every blob of an asset revision and makes it deployable.
    complete_asset_upload:
        "AssetService" / "CompleteAssetUpload" (CompleteAssetUploadRequest) -> CompleteAssetUploadResponse;
    /// Returns a READY asset revision, the project's head when `revision_id` is empty, with optional blob downloads.
    get_asset_revision: "AssetService" / "GetAssetRevision" (GetAssetRevisionRequest) -> GetAssetRevisionResponse;
    list_asset_revisions:
        "AssetService" / "ListAssetRevisions" (ListAssetRevisionsRequest) -> ListAssetRevisionsResponse;
    /// Moves the project's asset head if it is still `expected_head_id`; fails with `Aborted` otherwise.
    set_asset_head: "AssetService" / "SetAssetHead" (SetAssetHeadRequest) -> SetAssetHeadResponse;

    /// Claims a hostname for an environment and returns the DNS records to create; adding it again returns it.
    add_domain: "DomainService" / "AddDomain" (AddDomainRequest) -> AddDomainResponse;
    /// Checks the domain's DNS records now and marks it verified when they match.
    verify_domain: "DomainService" / "VerifyDomain" (VerifyDomainRequest) -> VerifyDomainResponse;
    list_domains: "DomainService" / "ListDomains" (ListDomainsRequest) -> ListDomainsResponse;
    remove_domain: "DomainService" / "RemoveDomain" (RemoveDomainRequest) -> RemoveDomainResponse;

    /// Creates or replaces a secret as a new version, which attached environments receive without a redeploy.
    set_secret: "SecretService" / "SetSecret" (SetSecretRequest) -> SetSecretResponse;
    /// Lists secret names and versions; values are write-only.
    list_secrets: "SecretService" / "ListSecrets" (ListSecretsRequest) -> ListSecretsResponse;
    delete_secret: "SecretService" / "DeleteSecret" (DeleteSecretRequest) -> DeleteSecretResponse;

    /// Core's status report, also its heartbeat; fenced by the lease from `attach`.
    report_status: "EnvironmentService" / "ReportStatus" (ReportStatusRequest) -> ReportStatusResponse;
    set_wake_alarm: "EnvironmentService" / "SetWakeAlarm" (SetWakeAlarmRequest) -> SetWakeAlarmResponse;
    ensure_capacity: "EnvironmentService" / "EnsureCapacity" (EnsureCapacityRequest) -> EnsureCapacityResponse;
    release_capacity: "EnvironmentService" / "ReleaseCapacity" (ReleaseCapacityRequest) -> ReleaseCapacityResponse;
    /// Lists the capacity management holds for the environment, which a core that takes over reads.
    list_capacity: "EnvironmentService" / "ListCapacity" (ListCapacityRequest) -> ListCapacityResponse;

    /// Records awake time spans; management drops records whose ID it already holds.
    report_usage: "EnvironmentService" / "ReportUsage" (ReportUsageRequest) -> ReportUsageResponse;
    /// Ships log lines; management drops entries whose instance and sequence it already holds.
    report_logs: "EnvironmentService" / "ReportLogs" (ReportLogsRequest) -> ReportLogsResponse;
    /// Ships metric samples, best effort.
    report_metrics: "EnvironmentService" / "ReportMetrics" (ReportMetricsRequest) -> ReportMetricsResponse;

    /// Asks for a sleeping environment to wake for an authenticated login or a ping.
    wake: "GatewayService" / "Wake" (WakeRequest) -> WakeResponse;
    /// Reports the server-list statuses a gateway answered, which it answers pings with while the environment sleeps.
    report_gateway_status: "GatewayService" / "ReportStatus"
        (GatewayServiceReportStatusRequest) -> GatewayServiceReportStatusResponse;

    /// Reports every core a cell holds, best effort.
    report_cores: "CellService" / "ReportCores" (ReportCoresRequest) -> ReportCoresResponse;
}

server_stream! {
    /// Registers an environment process and streams its desired state, including its log store and restore.
    attach: "EnvironmentService" / "Attach" (AttachRequest) -> AttachResponse;
    /// Streams one gateway's routing table: every route first, then changes.
    watch_routes: "GatewayService" / "WatchRoutes" (WatchRoutesRequest) -> WatchRoutesResponse;
    /// Registers a cell's agent and streams the cores it runs.
    attach_cell: "CellService" / "Attach" (CellServiceAttachRequest) -> CellServiceAttachResponse;
    /// Streams an environment's stored log entries, then new ones when following.
    read_logs: "LogService" / "ReadLogs" (ReadLogsRequest) -> ReadLogsResponse;
}
