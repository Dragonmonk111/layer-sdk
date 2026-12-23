//! Endpoint pool with donor-quorum semantics: agreement is required on the
//! proposal+payload bytes (digest identity), never on certificate bytes —
//! seats legitimately assemble different valid certificates for one height.

use anyhow::{bail, Context, Result};
use layer_proto::layer::lightclient::v1::{
    query_client::QueryClient, QueryBlockRequest, QueryBlockResponse, QueryCommitteeRequest,
    QueryCommitteeResponse, QueryLatestHeightRequest, QueryProofRequest, QueryProofResponse,
};
use std::time::Duration;

pub struct Pool {
    endpoints: Vec<String>,
    min_agree: usize,
}

pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);

impl Pool {
    pub fn new(endpoints: Vec<String>, min_agree: usize) -> Self {
        Pool {
            endpoints,
            min_agree,
        }
    }

    async fn client(endpoint: &str) -> Result<QueryClient<tonic::transport::Channel>> {
        QueryClient::connect(endpoint.to_string())
            .await
            .with_context(|| format!("connecting to {endpoint}"))
    }

    /// Highest finalized height across endpoints (a lagging endpoint can only
    /// lower the target, never inflate it — each served block is verified).
    pub async fn latest_height(&self) -> Result<u64> {
        let mut best = None;
        let mut errors = Vec::new();
        for ep in &self.endpoints {
            let fut = async {
                let mut c = Self::client(ep).await.map_err(|e| e.to_string())?;
                c.latest_height(QueryLatestHeightRequest {})
                    .await
                    .map_err(|e| e.to_string())
            };
            match tokio::time::timeout(REQUEST_TIMEOUT, fut).await {
                Ok(Ok(resp)) => {
                    let h = resp.into_inner().height;
                    best = Some(best.map_or(h, |b: u64| b.max(h)));
                }
                Ok(Err(e)) => errors.push(format!("{ep}: {e}")),
                Err(_) => errors.push(format!("{ep}: timeout")),
            }
        }
        best.ok_or_else(|| {
            anyhow::anyhow!("no endpoint served LatestHeight: {}", errors.join("; "))
        })
    }

    /// Fetch the finality record for `height` with donor-quorum agreement on
    /// proposal+payload bytes. Returns the agreed record.
    pub async fn block_at(&self, height: u64) -> Result<QueryBlockResponse> {
        let mut agreed: Option<QueryBlockResponse> = None;
        let mut count = 0usize;
        let mut errors = Vec::new();
        for ep in &self.endpoints {
            let fut = async {
                let mut c = Self::client(ep).await.map_err(|e| e.to_string())?;
                c.block(QueryBlockRequest { height })
                    .await
                    .map_err(|e| e.to_string())
            };
            match tokio::time::timeout(REQUEST_TIMEOUT, fut).await {
                Ok(Ok(resp)) => {
                    let rec = resp.into_inner();
                    if let Some(first) = &agreed {
                        if first.proposal_bytes != rec.proposal_bytes
                            || first.payload_bytes != rec.payload_bytes
                        {
                            bail!(
                                "endpoint disagreement at height {height}: {ep} serves a \
                                 DIFFERENT proposal/payload — refusing to pick a winner"
                            );
                        }
                        count += 1;
                    } else {
                        agreed = Some(rec);
                        count = 1;
                    }
                    if count >= self.min_agree {
                        return Ok(agreed.unwrap());
                    }
                }
                Ok(Err(e)) => errors.push(format!("{ep}: {e}")),
                Err(_) => errors.push(format!("{ep}: timeout")),
            }
        }
        bail!(
            "height {height}: only {} agreement(s), need {} — {}",
            count,
            self.min_agree,
            errors.join("; ")
        )
    }

    pub async fn proof(&self, key: Vec<u8>) -> Result<QueryProofResponse> {
        let mut errors = Vec::new();
        for ep in &self.endpoints {
            let fut = async {
                let mut c = Self::client(ep).await.map_err(|e| e.to_string())?;
                c.proof(QueryProofRequest { key: key.clone() })
                    .await
                    .map_err(|e| e.to_string())
            };
            match tokio::time::timeout(REQUEST_TIMEOUT, fut).await {
                Ok(Ok(resp)) => return Ok(resp.into_inner()),
                Ok(Err(e)) => errors.push(format!("{ep}: {e}")),
                Err(_) => errors.push(format!("{ep}: timeout")),
            }
        }
        bail!("no endpoint served Proof: {}", errors.join("; "))
    }

    pub async fn committee(&self) -> Result<QueryCommitteeResponse> {
        let mut errors = Vec::new();
        for ep in &self.endpoints {
            let fut = async {
                let mut c = Self::client(ep).await.map_err(|e| e.to_string())?;
                c.committee(QueryCommitteeRequest {})
                    .await
                    .map_err(|e| e.to_string())
            };
            match tokio::time::timeout(REQUEST_TIMEOUT, fut).await {
                Ok(Ok(resp)) => return Ok(resp.into_inner()),
                Ok(Err(e)) => errors.push(format!("{ep}: {e}")),
                Err(_) => errors.push(format!("{ep}: timeout")),
            }
        }
        bail!("no endpoint served Committee: {}", errors.join("; "))
    }
}
