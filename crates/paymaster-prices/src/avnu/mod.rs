use std::time::Duration;

use paymaster_common::cache::ExpirableCache;
use paymaster_starknet::constants::Token;
use paymaster_starknet::math::normalize_felt;
use paymaster_starknet::Configuration as StarknetConfiguration;
use reqwest::header::{HeaderMap, HeaderValue};
use reqwest::{Client as HTTPClient, Url};
use serde::{Deserialize, Serialize};
use serde_json::json;
use serde_with::serde_as;
use starknet::core::types::Felt;

use crate::decimals::DecimalsResolver;
use crate::{Error, PriceClient, PriceOracleConfiguration, TokenPrice};

pub const DEFAULT_AVNU_PRICE_SEPOLIA_ENDPOINT: &str = "https://sepolia.api.avnu.fi";
pub const DEFAULT_AVNU_PRICE_MAINNET_ENDPOINT: &str = "https://starknet.api.avnu.fi";

#[serde_as]
#[derive(Deserialize, Clone, Copy, Debug)]
struct Price {
    #[serde(rename = "usdPrice")]
    pub price_in_usd: f64,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct AVNUPriceClientConfiguration {
    pub endpoint: String,
    pub api_key: String,
    pub starknet: StarknetConfiguration,
}

impl From<AVNUPriceClientConfiguration> for PriceOracleConfiguration {
    fn from(value: AVNUPriceClientConfiguration) -> Self {
        Self::AVNU(value)
    }
}

#[derive(Clone)]
pub struct AVNUPriceOracle {
    endpoint: String,
    client: HTTPClient,
    cache: ExpirableCache<Felt, Price>,

    resolver: DecimalsResolver,
}

impl From<AVNUPriceOracle> for PriceClient {
    fn from(value: AVNUPriceOracle) -> Self {
        Self::AVNU(value)
    }
}

impl AVNUPriceOracle {
    pub fn new(configuration: &AVNUPriceClientConfiguration) -> Self {
        let mut headers = HeaderMap::new();
        headers.insert("x-api-key", HeaderValue::from_str(&configuration.api_key).expect("invalid api key"));

        Self {
            endpoint: configuration.endpoint.clone(),
            client: HTTPClient::builder()
                .default_headers(headers)
                .timeout(Duration::from_secs(3))
                .build()
                .expect("invalid client"),

            resolver: DecimalsResolver::new(&configuration.starknet),
            cache: ExpirableCache::new(128),
        }
    }

    pub async fn fetch_token(&self, address: &Felt) -> Result<TokenPrice, Error> {
        let (price_in_strk, decimals) = self.resolver.resolve_with_price(address, self.price_in_strk(address)).await?;
        Ok(TokenPrice {
            address: *address,
            decimals,
            price_in_strk,
        })
    }

    async fn price_in_strk(&self, address: &Felt) -> Result<Felt, Error> {
        let strk_price = self.fetch_token_by_address(&Token::STRK_ADDRESS).await?;
        if !strk_price.price_in_usd.is_normal() {
            return Err(Error::InvalidPrice(*address));
        }

        let token_price = if *address == Token::STRK_ADDRESS {
            strk_price
        } else {
            self.fetch_token_by_address(address).await?
        };
        Ok(normalize_felt(token_price.price_in_usd / strk_price.price_in_usd, 18))
    }

    async fn fetch_token_by_address(&self, address: &Felt) -> Result<Price, Error> {
        if let Some(price) = self.fetch_token_from_cache(address) {
            return Ok(price);
        }

        self.fetch_token_from_avnu(address).await
    }

    fn fetch_token_from_cache(&self, address: &Felt) -> Option<Price> {
        self.cache.get_if_not_expired(address)
    }

    async fn fetch_token_from_avnu(&self, address: &Felt) -> Result<Price, Error> {
        let url = Url::parse(&self.endpoint)
            .and_then(|x| x.join("/v1/tokens/prices"))
            .map_err(|e| Error::URL(e.to_string()))?;

        // Fetch
        let response = self
            .client
            .post(url.clone())
            .json(&json!({ "tokens": [address.to_hex_string()] }))
            .send()
            .await?;

        let status = response.status();
        let text = response.text().await?;

        if !status.is_success() {
            return Err(Error::Internal(format!("request error url={} status={}, body={}", url, status, text)));
        }

        let price = serde_json::from_str::<Vec<Price>>(&text)
            .map_err(|e| Error::Format(e.to_string()))?
            .first()
            .cloned()
            .ok_or(Error::InvalidPrice(*address))?;

        self.cache.insert(*address, price, Duration::from_secs(3));
        Ok(price)
    }
}

#[cfg(test)]
mod tests {
    use paymaster_starknet::constants::Token;
    use paymaster_starknet::{ChainID, DEFAULT_SEPOLIA_RPC_ENDPOINT};
    use starknet::core::types::Felt;

    use crate::avnu::{AVNUPriceClientConfiguration, AVNUPriceOracle};

    #[tokio::test]
    async fn failed_price_does_not_cache_speculative_decimals() {
        check_price_retry(Token::ETH_ADDRESS).await;
    }

    #[tokio::test]
    async fn cold_strk_fetch_reads_decimals_even_while_price_is_pending() {
        check_price_retry(Token::STRK_ADDRESS).await;
    }

    async fn check_price_retry(token: Felt) {
        use serde_json::json;
        use wiremock::matchers::{body_json, path};
        use wiremock::{Mock, MockServer, Request, ResponseTemplate};

        let server = MockServer::start().await;
        let oracle = AVNUPriceOracle::new(&AVNUPriceClientConfiguration {
            endpoint: server.uri(),
            api_key: "test".into(),
            starknet: paymaster_starknet::Configuration {
                endpoint: server.uri(),
                timeout: 3,
                chain_id: ChainID::Sepolia,
                fallbacks: vec![],
                max_l2_gas_amount: paymaster_starknet::default_max_l2_gas_amount(),
            },
        });
        let price = ResponseTemplate::new(200).set_body_json(json!([{"usdPrice": 1.0}]));
        if token != Token::STRK_ADDRESS {
            Mock::given(body_json(json!({"tokens": [Token::STRK_ADDRESS.to_hex_string()]})))
                .respond_with(price.clone())
                .mount(&server)
                .await;
        }
        let decimals = |value: &'static str| {
            Mock::given(path("/"))
                .respond_with(move |req: &Request| {
                    let id = req.body_json::<serde_json::Value>().unwrap()["id"].clone();
                    ResponseTemplate::new(200).set_body_json(json!({"jsonrpc":"2.0", "id":id, "result":[value]}))
                })
                .expect(1)
        };
        // Let the first decimals read complete before the price fails.
        decimals("0x6").up_to_n_times(1).mount(&server).await;
        Mock::given(body_json(json!({"tokens": [token.to_hex_string()]})))
            .respond_with(ResponseTemplate::new(503).set_delay(std::time::Duration::from_millis(100)))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        assert!(oracle.fetch_token(&token).await.is_err());

        decimals("0x12").mount(&server).await;
        Mock::given(path("/v1/tokens/prices")).respond_with(price).mount(&server).await;
        assert_eq!(oracle.fetch_token(&token).await.unwrap().decimals, 18);
        // A successful lookup should be cached, so the RPC mock expects just one retry.
        assert_eq!(oracle.fetch_token(&token).await.unwrap().decimals, 18);
    }

    #[ignore] // Require API key
    #[tokio::test]
    async fn should_return_tokens() {
        // Given
        let oracle = AVNUPriceOracle::new(&AVNUPriceClientConfiguration {
            endpoint: DEFAULT_SEPOLIA_RPC_ENDPOINT.to_string(),
            api_key: String::from("dummy-key"),
            starknet: paymaster_starknet::Configuration {
                endpoint: DEFAULT_SEPOLIA_RPC_ENDPOINT.to_string(),
                chain_id: ChainID::Sepolia,
                timeout: 10,
                fallbacks: vec![],
                max_l2_gas_amount: paymaster_starknet::default_max_l2_gas_amount(),
            },
        });

        // When
        let result = oracle.fetch_token(&Token::ETH_ADDRESS).await.unwrap();

        // Then
        assert_eq!(result.address, Token::ETH_ADDRESS);
        assert!(result.price_in_strk > Felt::ZERO);
    }
}
