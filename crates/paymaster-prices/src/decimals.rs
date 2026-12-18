use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;

use paymaster_common::concurrency::try_join_ordered;
use paymaster_starknet::math::felt_to_u128;
use paymaster_starknet::{Client, Configuration};
use starknet::core::types::{Felt, FunctionCall};
use starknet::macros::selector;
use tokio::sync::RwLock;

use crate::Error;

#[derive(Clone)]
pub struct DecimalsResolver {
    client: Client,

    cache: Arc<RwLock<HashMap<Felt, i64>>>,
}

impl DecimalsResolver {
    pub fn new(configuration: &Configuration) -> Self {
        Self {
            client: Client::new(configuration),

            cache: Arc::default(),
        }
    }

    pub async fn resolve_with_price<P>(&self, token: &Felt, price: impl Future<Output = Result<P, Error>>) -> Result<(P, i64), Error> {
        let cached = self.cache.read().await.get(token).copied();
        if let Some(decimals) = cached {
            return Ok((price.await?, decimals));
        }

        // Decimals have no TTL. Only commit the speculative read once pricing succeeds.
        let (price, decimals) = try_join_ordered(price, self.resolve_from_starknet(token)).await?;
        self.cache.write().await.insert(*token, decimals);
        Ok((price, decimals))
    }

    async fn resolve_from_starknet(&self, token: &Felt) -> Result<i64, Error> {
        let results = self
            .client
            .call(&FunctionCall {
                contract_address: *token,
                entry_point_selector: selector!("decimals"),
                calldata: vec![],
            })
            .await
            .map_err(|_| Error::InvalidDecimals(*token))?;

        let value = results.first().cloned().ok_or(Error::InvalidPrice(*token))?;

        felt_to_u128(value).map(|x| x as i64).map_err(|_| Error::InvalidPrice(*token))
    }
}
