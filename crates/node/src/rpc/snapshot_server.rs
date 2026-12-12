//! One-shot, loopback-only snapshot bootstrap before genesis insertion.
//! No wallet, P2P listener or normal RPC dispatch is active in this mode.
use super::*;

pub(crate) async fn serve_snapshot_import<S: fluxd_storage::KeyValueStore>(
    addr: SocketAddr,
    auth: &RpcAuth,
    chain: &ChainState<S>,
    params: &ChainParams,
    dir: &Path,
) -> Result<(), String> {
    let listener = TcpListener::bind(addr).await.map_err(|e| e.to_string())?;
    let bound = listener.local_addr().map_err(|e| e.to_string())?;
    let limiter = RpcAuthRateLimiter::default();
    let write_lock = Mutex::new(());
    log_info!("Waiting for an authenticated loadtxoutset request on {bound}");
    loop {
        let (mut stream, peer) = listener.accept().await.map_err(|e| e.to_string())?;
        if !peer.ip().is_loopback() {
            continue;
        }
        let request = match read_http_request_guarded(
            &mut stream,
            RPC_PREAUTH_HEADER_TIMEOUT,
            RPC_READ_TIMEOUT,
            Some(auth),
            Some(bound),
            Some(peer.ip()),
            Some(&limiter),
            None,
        )
        .await
        {
            Ok(req) => req,
            Err(err) => {
                let response = match err {
                    RpcHttpReadError::Unauthorized => build_unauthorized(),
                    RpcHttpReadError::HttpError {
                        status,
                        body,
                        retry_after_secs,
                    } => {
                        if retry_after_secs.is_some() {
                            build_too_many_requests(retry_after_secs, body)
                        } else {
                            build_response(status, "text/plain", body)
                        }
                    }
                    RpcHttpReadError::Io(_) => continue,
                };
                let _ = write_http_response(&mut stream, &response).await;
                continue;
            }
        };
        let call = serde_json::from_slice::<Value>(&request.body).unwrap_or(Value::Null);
        let id = call["id"].clone();
        let result = if request.method != "POST"
            || request.path != "/"
            || call["method"].as_str() != Some("loadtxoutset")
        {
            Err(RpcError::new(
                RPC_METHOD_NOT_FOUND,
                "snapshot serve accepts only loadtxoutset",
            ))
        } else if let Some(args) = call["params"].as_array() {
            rpc_loadtxoutset(chain, &write_lock, args.clone(), params, dir)
        } else {
            Err(RpcError::new(
                RPC_INVALID_REQUEST,
                "params must be an array",
            ))
        };
        let complete = result.is_ok();
        let body = match result {
            Ok(value) => rpc_ok(id, value),
            Err(err) => rpc_error(id, err.code, err.message),
        };
        let response = build_response("200 OK", "application/json", &body.to_string());
        let reply = write_http_response(&mut stream, &response).await;
        if complete {
            log_info!("Snapshot imported. Start the node normally to begin synchronization.");
            return reply;
        }
        chain
            .check_snapshot_import_complete()
            .map_err(|e| e.to_string())?;
        if chain.best_block().map_err(|e| e.to_string())?.is_some() {
            return Err("snapshot imported but finalization failed, check the reindex guard before continuing".into());
        }
    }
}
