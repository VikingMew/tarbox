use crate::csi::proto::{
    ControllerExpandVolumeRequest, ControllerExpandVolumeResponse,
    ControllerGetCapabilitiesRequest, ControllerGetCapabilitiesResponse, CreateSnapshotRequest,
    CreateSnapshotResponse, CreateVolumeRequest, CreateVolumeResponse, DeleteSnapshotRequest,
    DeleteSnapshotResponse, DeleteVolumeRequest, DeleteVolumeResponse, ListSnapshotsRequest,
    ListSnapshotsResponse, ListVolumesRequest, ListVolumesResponse, Snapshot,
    ValidateVolumeCapabilitiesRequest, ValidateVolumeCapabilitiesResponse, Volume,
    controller_server::Controller,
};
use crate::csi::{SnapshotManager, TenantMapper};
use crate::storage::TenantOperations;
use crate::storage::traits::TenantRepository;
use std::sync::Arc;
use tonic::{Request, Response, Status};
use uuid::Uuid;

/// Controller Service implementation
///
/// Handles volume lifecycle: create, delete, snapshot, clone, expand
#[derive(Clone)]
pub struct ControllerService {
    tenant_mapper: Arc<TenantMapper<'static>>,
    snapshot_manager: Arc<SnapshotManager<'static>>,
    tenant_ops: Arc<TenantOperations<'static>>,
}

impl ControllerService {
    pub fn new(
        tenant_mapper: Arc<TenantMapper<'static>>,
        snapshot_manager: Arc<SnapshotManager<'static>>,
        tenant_ops: Arc<TenantOperations<'static>>,
    ) -> Self {
        Self { tenant_mapper, snapshot_manager, tenant_ops }
    }

    fn page<T>(mut rows: Vec<T>, token: &str, max: i32) -> Result<(Vec<T>, String), Status> {
        if max < 0 {
            return Err(Status::invalid_argument("Negative max_entries"));
        }
        let offset = if token.is_empty() {
            0
        } else {
            token.parse::<usize>().map_err(|_| Status::aborted("Invalid token"))?
        };
        if offset > rows.len() {
            return Err(Status::aborted("Unknown token"));
        }
        let mut rows = rows.split_off(offset);
        let mut next = String::new();
        if max > 0 && rows.len() > max as usize {
            rows.truncate(max as usize);
            next = (offset + rows.len()).to_string();
        }
        Ok((rows, next))
    }

    fn to_snapshot(layer: crate::storage::Layer) -> Snapshot {
        Snapshot {
            snapshot_id: layer.layer_id.to_string(),
            source_volume_id: layer.tenant_id.to_string(),
            creation_time: Some(prost_types::Timestamp {
                seconds: layer.created_at.timestamp(),
                nanos: 0,
            }),
            ready_to_use: true,
            size_bytes: layer.total_size,
            group_snapshot_id: String::new(),
        }
    }
    fn extract_pvc_info(
        parameters: &std::collections::HashMap<String, String>,
    ) -> (String, String) {
        let namespace = parameters
            .get("csi.storage.k8s.io/pvc/namespace")
            .cloned()
            .unwrap_or_else(|| "default".to_string());
        let pvc_name = parameters
            .get("csi.storage.k8s.io/pvc/name")
            .cloned()
            .unwrap_or_else(|| "unknown".to_string());
        (namespace, pvc_name)
    }
}

#[tonic::async_trait]
impl Controller for ControllerService {
    async fn create_volume(
        &self,
        request: Request<CreateVolumeRequest>,
    ) -> Result<Response<CreateVolumeResponse>, Status> {
        let req = request.into_inner();

        if req.name.is_empty() || req.volume_capabilities.is_empty() {
            return Err(Status::invalid_argument("Name and volume capabilities required"));
        }
        use crate::csi::proto::volume_content_source::Type;
        use crate::storage::tenant::VolumeSource;
        let source = match req.volume_content_source.as_ref().and_then(|s| s.r#type.as_ref()) {
            Some(Type::Volume(v)) => {
                let id = Uuid::parse_str(&v.volume_id)
                    .map_err(|_| Status::not_found("Unknown volume"))?;
                if self
                    .tenant_ops
                    .get_by_id(id)
                    .await
                    .map_err(|e| Status::internal(e.to_string()))?
                    .and_then(|t| t.quota_bytes)
                    .is_none()
                {
                    return Err(Status::not_found("Unknown volume"));
                }
                Some(VolumeSource::Volume(id))
            }
            Some(Type::Snapshot(v)) => {
                let id = Uuid::parse_str(&v.snapshot_id)
                    .map_err(|_| Status::not_found("Unknown snapshot"))?;
                if self
                    .snapshot_manager
                    .filter(None, Some(id))
                    .await
                    .map_err(|e| Status::internal(e.to_string()))?
                    .is_empty()
                {
                    return Err(Status::not_found("Unknown snapshot"));
                }
                Some(VolumeSource::Snapshot(id))
            }
            None if req.volume_content_source.is_some() => {
                return Err(Status::invalid_argument("Empty source"));
            }
            None => None,
        };
        let (namespace, mut pvc_name) = Self::extract_pvc_info(&req.parameters);
        if !req.parameters.contains_key("csi.storage.k8s.io/pvc/name") {
            pvc_name = format!("csi-{}", blake3::hash(req.name.as_bytes()));
        }

        // Get capacity (default to 1GB if not specified)
        let capacity_bytes = req
            .capacity_range
            .as_ref()
            .and_then(|r| r.required_bytes.into())
            .unwrap_or(1024 * 1024 * 1024); // 1GB default

        if let Some(range) = &req.capacity_range
            && (range.required_bytes < 0
                || range.limit_bytes < 0
                || (range.limit_bytes > 0 && range.required_bytes > range.limit_bytes))
        {
            return Err(Status::invalid_argument("Invalid capacity range"));
        }
        let capacity_bytes = if capacity_bytes == 0 {
            req.capacity_range.as_ref().map(|r| r.limit_bytes).filter(|v| *v > 0).unwrap_or(1 << 30)
        } else {
            capacity_bytes
        };
        // Create tenant
        let tenant_id = self
            .tenant_ops
            .provision(
                TenantMapper::format_tenant_name(&namespace, &pvc_name),
                capacity_bytes,
                source,
            )
            .await
            .map_err(|e| Status::internal(format!("Failed to create tenant: {}", e)))?;

        let capacity_bytes = self
            .tenant_ops
            .get_by_id(tenant_id)
            .await
            .map_err(|e| Status::internal(e.to_string()))?
            .and_then(|t| t.quota_bytes)
            .ok_or_else(|| Status::failed_precondition("Missing volume quota"))?;
        if let Some(range) = req.capacity_range
            && (capacity_bytes < range.required_bytes
                || (range.limit_bytes > 0 && capacity_bytes > range.limit_bytes))
        {
            return Err(Status::already_exists("Incompatible volume capacity"));
        }
        // Create volume response
        let volume = Volume {
            volume_id: tenant_id.to_string(),
            capacity_bytes,
            volume_context: req.parameters,
            content_source: req.volume_content_source,
            accessible_topology: vec![],
        };

        Ok(Response::new(CreateVolumeResponse { volume: Some(volume) }))
    }

    async fn delete_volume(
        &self,
        request: Request<DeleteVolumeRequest>,
    ) -> Result<Response<DeleteVolumeResponse>, Status> {
        let req = request.into_inner();

        if req.volume_id.is_empty() {
            return Err(Status::invalid_argument("Volume ID required"));
        }
        if Uuid::parse_str(&req.volume_id).is_err() {
            return Ok(Response::new(DeleteVolumeResponse {}));
        }
        self.tenant_mapper
            .delete_tenant_for_volume(&req.volume_id)
            .await
            .map_err(|e| Status::internal(format!("Failed to delete tenant: {}", e)))?;

        Ok(Response::new(DeleteVolumeResponse {}))
    }

    async fn controller_publish_volume(
        &self,
        _request: Request<crate::csi::proto::ControllerPublishVolumeRequest>,
    ) -> Result<Response<crate::csi::proto::ControllerPublishVolumeResponse>, Status> {
        // Tarbox doesn't require attach/detach
        Ok(Response::new(crate::csi::proto::ControllerPublishVolumeResponse {
            publish_context: Default::default(),
        }))
    }

    async fn controller_unpublish_volume(
        &self,
        _request: Request<crate::csi::proto::ControllerUnpublishVolumeRequest>,
    ) -> Result<Response<crate::csi::proto::ControllerUnpublishVolumeResponse>, Status> {
        // Tarbox doesn't require attach/detach
        Ok(Response::new(crate::csi::proto::ControllerUnpublishVolumeResponse {}))
    }

    async fn validate_volume_capabilities(
        &self,
        request: Request<ValidateVolumeCapabilitiesRequest>,
    ) -> Result<Response<ValidateVolumeCapabilitiesResponse>, Status> {
        let req = request.into_inner();

        if req.volume_id.is_empty() || req.volume_capabilities.is_empty() {
            return Err(Status::invalid_argument("Volume and capabilities required"));
        }
        // Parse volume ID
        let tenant_id = self
            .tenant_mapper
            .parse_volume_id(&req.volume_id)
            .map_err(|e| Status::not_found(format!("Unknown volume_id: {}", e)))?;

        // Check if tenant exists
        let _tenant = self
            .tenant_ops
            .get_by_id(tenant_id)
            .await
            .map_err(|e| Status::internal(format!("Failed to get tenant: {}", e)))?
            .ok_or_else(|| Status::not_found("Volume not found"))?;

        // Validate capabilities (we support all POSIX operations)
        Ok(Response::new(ValidateVolumeCapabilitiesResponse {
            confirmed: Some(crate::csi::proto::validate_volume_capabilities_response::Confirmed {
                volume_context: Default::default(),
                volume_capabilities: req.volume_capabilities,
                parameters: Default::default(),
                mutable_parameters: Default::default(),
            }),
            message: String::new(),
        }))
    }

    async fn list_volumes(
        &self,
        request: Request<ListVolumesRequest>,
    ) -> Result<Response<ListVolumesResponse>, Status> {
        let req = request.into_inner();

        // List all tenants
        let tenants = self
            .tenant_ops
            .list()
            .await
            .map_err(|e| Status::internal(format!("Failed to list tenants: {}", e)))?;

        let entries: Vec<_> = tenants
            .into_iter()
            .filter(|tenant| tenant.quota_bytes.is_some())
            .map(|tenant| crate::csi::proto::list_volumes_response::Entry {
                volume: Some(Volume {
                    volume_id: tenant.tenant_id.to_string(),
                    capacity_bytes: tenant.quota_bytes.unwrap_or_default(),
                    volume_context: Default::default(),
                    content_source: None,
                    accessible_topology: vec![],
                }),
                status: None,
            })
            .collect();

        let (entries, next_token) = Self::page(entries, &req.starting_token, req.max_entries)?;
        Ok(Response::new(ListVolumesResponse { entries, next_token }))
    }

    async fn get_capacity(
        &self,
        _request: Request<crate::csi::proto::GetCapacityRequest>,
    ) -> Result<Response<crate::csi::proto::GetCapacityResponse>, Status> {
        // Return unlimited capacity
        Ok(Response::new(crate::csi::proto::GetCapacityResponse {
            available_capacity: i64::MAX,
            maximum_volume_size: None,
            minimum_volume_size: None,
        }))
    }

    async fn controller_get_capabilities(
        &self,
        _request: Request<ControllerGetCapabilitiesRequest>,
    ) -> Result<Response<ControllerGetCapabilitiesResponse>, Status> {
        use crate::csi::proto::controller_service_capability::{Rpc, rpc::Type};

        let capabilities = vec![
            Type::CreateDeleteVolume,
            Type::ListVolumes,
            Type::GetCapacity,
            Type::CreateDeleteSnapshot,
            Type::ListSnapshots,
            Type::CloneVolume,
            Type::ExpandVolume,
        ]
        .into_iter()
        .map(|t| crate::csi::proto::ControllerServiceCapability {
            r#type: Some(crate::csi::proto::controller_service_capability::Type::Rpc(Rpc {
                r#type: t as i32,
            })),
        })
        .collect();

        Ok(Response::new(ControllerGetCapabilitiesResponse { capabilities }))
    }

    async fn create_snapshot(
        &self,
        request: Request<CreateSnapshotRequest>,
    ) -> Result<Response<CreateSnapshotResponse>, Status> {
        let req = request.into_inner();

        // Parse volume ID
        let tenant_id = self
            .tenant_mapper
            .parse_volume_id(&req.source_volume_id)
            .map_err(|e| Status::invalid_argument(format!("Invalid volume_id: {}", e)))?;

        if req.name.is_empty() {
            return Err(Status::invalid_argument("Missing snapshot name"));
        }
        // Create snapshot
        let layer =
            self.snapshot_manager.create_snapshot(tenant_id, &req.name).await.map_err(|e| {
                match e.downcast_ref::<sqlx::Error>() {
                    Some(sqlx::Error::Database(db)) if db.is_unique_violation() => {
                        Status::already_exists("Snapshot name in use")
                    }
                    Some(sqlx::Error::RowNotFound) => {
                        Status::not_found("Source volume unavailable")
                    }
                    _ => Status::internal(e.to_string()),
                }
            })?;

        let snapshot = Self::to_snapshot(layer);
        Ok(Response::new(CreateSnapshotResponse { snapshot: Some(snapshot) }))
    }

    async fn delete_snapshot(
        &self,
        request: Request<DeleteSnapshotRequest>,
    ) -> Result<Response<DeleteSnapshotResponse>, Status> {
        let req = request.into_inner();

        // Parse snapshot ID
        if req.snapshot_id.is_empty() {
            return Err(Status::invalid_argument("Snapshot ID required"));
        }
        let Ok(snapshot_id) = Uuid::parse_str(&req.snapshot_id) else {
            return Ok(Response::new(DeleteSnapshotResponse {}));
        };

        self.snapshot_manager
            .delete_by_id(snapshot_id)
            .await
            .map_err(|e| Status::internal(e.to_string()))?;

        Ok(Response::new(DeleteSnapshotResponse {}))
    }

    async fn list_snapshots(
        &self,
        request: Request<ListSnapshotsRequest>,
    ) -> Result<Response<ListSnapshotsResponse>, Status> {
        let req = request.into_inner();

        if [&req.source_volume_id, &req.snapshot_id]
            .iter()
            .any(|id| !id.is_empty() && Uuid::parse_str(id).is_err())
        {
            return Ok(Response::new(ListSnapshotsResponse::default()));
        }
        let parse = |id: &str| {
            if id.is_empty() {
                Ok(None)
            } else {
                Uuid::parse_str(id).map(Some).map_err(|_| Status::invalid_argument("Invalid UUID"))
            }
        };
        let layers = self
            .snapshot_manager
            .filter(parse(&req.source_volume_id)?, parse(&req.snapshot_id)?)
            .await
            .map_err(|e| Status::internal(e.to_string()))?;
        let entries: Vec<_> = layers
            .into_iter()
            .map(|layer| crate::csi::proto::list_snapshots_response::Entry {
                snapshot: Some(Self::to_snapshot(layer)),
            })
            .collect();

        let (entries, next_token) = Self::page(entries, &req.starting_token, req.max_entries)?;
        Ok(Response::new(ListSnapshotsResponse { entries, next_token }))
    }

    async fn controller_expand_volume(
        &self,
        request: Request<ControllerExpandVolumeRequest>,
    ) -> Result<Response<ControllerExpandVolumeResponse>, Status> {
        let req = request.into_inner();

        // Parse volume ID
        let tenant_id = self
            .tenant_mapper
            .parse_volume_id(&req.volume_id)
            .map_err(|e| Status::invalid_argument(format!("Invalid volume_id: {}", e)))?;

        let range =
            req.capacity_range.ok_or_else(|| Status::invalid_argument("Missing capacity range"))?;
        if range.required_bytes <= 0
            || range.limit_bytes < 0
            || (range.limit_bytes > 0 && range.limit_bytes < range.required_bytes)
        {
            return Err(Status::invalid_argument("Invalid capacity range"));
        }
        let new_capacity = self
            .tenant_ops
            .expand_quota(tenant_id, range.required_bytes)
            .await
            .map_err(|e| Status::internal(e.to_string()))?
            .ok_or_else(|| Status::not_found("Volume not found"))?;
        if range.limit_bytes > 0 && new_capacity > range.limit_bytes {
            return Err(Status::out_of_range("Existing capacity exceeds limit"));
        }

        Ok(Response::new(ControllerExpandVolumeResponse {
            capacity_bytes: new_capacity,
            node_expansion_required: false,
        }))
    }

    async fn controller_get_volume(
        &self,
        _request: Request<crate::csi::proto::ControllerGetVolumeRequest>,
    ) -> Result<Response<crate::csi::proto::ControllerGetVolumeResponse>, Status> {
        Err(Status::unimplemented("ControllerGetVolume not implemented"))
    }

    async fn controller_modify_volume(
        &self,
        _request: Request<crate::csi::proto::ControllerModifyVolumeRequest>,
    ) -> Result<Response<crate::csi::proto::ControllerModifyVolumeResponse>, Status> {
        Err(Status::unimplemented("ControllerModifyVolume not implemented"))
    }

    async fn get_snapshot(
        &self,
        request: Request<crate::csi::proto::GetSnapshotRequest>,
    ) -> Result<Response<crate::csi::proto::GetSnapshotResponse>, Status> {
        let req = request.into_inner();

        // Parse snapshot ID
        let snapshot_id = uuid::Uuid::parse_str(&req.snapshot_id)
            .map_err(|e| Status::invalid_argument(format!("Invalid snapshot_id: {}", e)))?;

        let layer = self
            .snapshot_manager
            .filter(None, Some(snapshot_id))
            .await
            .map_err(|e| Status::internal(e.to_string()))?
            .pop()
            .ok_or_else(|| Status::not_found("Snapshot not found"))?;
        Ok(Response::new(crate::csi::proto::GetSnapshotResponse {
            snapshot: Some(Self::to_snapshot(layer)),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_pvc_info() {
        let mut params = std::collections::HashMap::new();
        params.insert("csi.storage.k8s.io/pvc/namespace".to_string(), "default".to_string());
        params.insert("csi.storage.k8s.io/pvc/name".to_string(), "my-pvc".to_string());

        let (ns, name) = ControllerService::extract_pvc_info(&params);
        assert_eq!(ns, "default");
        assert_eq!(name, "my-pvc");
    }

    #[test]
    fn test_extract_pvc_info_defaults() {
        let params = std::collections::HashMap::new();
        let (ns, name) = ControllerService::extract_pvc_info(&params);
        assert_eq!(ns, "default");
        assert_eq!(name, "unknown");
    }
}
