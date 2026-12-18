use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;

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

        let read = self.resolve_from_starknet(token);
        tokio::pin!(price, read);
        let (price, read) = tokio::select! {
            biased;
            result = &mut price => {
                let price = result?;
                // Another lookup may have filled the cache while pricing was pending.
                if let Some(decimals) = self.cache.read().await.get(token).copied() {
                    return Ok((price, decimals));
                }
                (price, read.await)
            },
            result = &mut read => (price.await?, result),
        };

        let decimals = match read {
            Ok(value) => *self.cache.write().await.entry(*token).or_insert(value),
            Err(error) => self.cache.read().await.get(token).copied().ok_or(error)?,
        };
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

#[cfg(test)]
mod tests {
    use std::future::ready;
    use std::sync::Arc;
    use std::time::Duration;

    use paymaster_starknet::{constants::Token, ChainID, Configuration};
    use serde_json::json;
    use tokio::sync::Notify;
    use wiremock::matchers::path;
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    use super::DecimalsResolver;

    #[tokio::test]
    async fn slow_price_cannot_overwrite_decimals_cached_by_another_request() {
        check_concurrent_lookup(json!(["0x6"]), Duration::ZERO).await;
    }

    #[tokio::test]
    async fn failed_decimals_read_uses_value_cached_while_price_was_pending() {
        check_concurrent_lookup(json!([]), Duration::ZERO).await;
    }

    #[tokio::test]
    async fn price_ready_uses_cached_decimals_without_waiting_for_pending_rpc() {
        // Keep the first response pending beyond the deadline, even after the second lookup succeeds.
        let lookup = check_concurrent_lookup(json!(["0x6"]), Duration::from_secs(10));
        tokio::time::timeout(Duration::from_secs(2), lookup)
            .await
            .expect("a cached value should make the outstanding decimals RPC unnecessary");
    }

    fn resolver(server: &MockServer) -> DecimalsResolver {
        DecimalsResolver::new(&Configuration {
            chain_id: ChainID::Sepolia,
            endpoint: server.uri(),
            timeout: 3,
            fallbacks: vec![],
            max_l2_gas_amount: paymaster_starknet::default_max_l2_gas_amount(),
        })
    }

    #[tokio::test]
    async fn failed_decimals_read_without_cached_value_preserves_error() {
        let server = MockServer::start().await;
        let resolver = resolver(&server);
        let token = Token::ETH_ADDRESS;
        Mock::given(path("/"))
            .respond_with(ResponseTemplate::new(503))
            .expect(1)
            .mount(&server)
            .await;
        let result = resolver.resolve_with_price(&token, ready(Ok(()))).await;
        assert!(matches!(result, Err(crate::Error::InvalidDecimals(address)) if address == token));
    }

    async fn check_concurrent_lookup(first_result: serde_json::Value, first_delay: Duration) {
        let server = MockServer::start().await;
        let resolver = resolver(&server);
        let token = Token::ETH_ADDRESS;
        let first_read = Arc::new(Notify::new());
        for (index, result) in [first_result, json!(["0x12"])].into_iter().enumerate() {
            let first_read = first_read.clone();
            Mock::given(path("/"))
                .respond_with(move |req: &Request| {
                    let id = req.body_json::<serde_json::Value>().unwrap()["id"].clone();
                    let response = ResponseTemplate::new(200).set_body_json(json!({"jsonrpc":"2.0", "id":id, "result":result}));
                    if index == 0 {
                        first_read.notify_one();
                        response.set_delay(first_delay)
                    } else {
                        response
                    }
                })
                .up_to_n_times(1)
                .expect(1)
                .mount(&server)
                .await;
        }

        // Hold the first price until the second lookup has cached the corrected decimals.
        let slow_price = async {
            tokio::time::timeout(Duration::from_secs(3), first_read.notified())
                .await
                .unwrap();
            let (_, fast) = resolver.resolve_with_price(&token, ready(Ok(()))).await?;
            assert_eq!(fast, 18);
            Ok(())
        };
        let (_, slow) = resolver.resolve_with_price(&token, slow_price).await.unwrap();
        let (_, cached) = resolver.resolve_with_price(&token, ready(Ok(()))).await.unwrap();
        assert_eq!((slow, cached), (18, 18));
    }
}
