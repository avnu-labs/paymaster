use paymaster_common::concurrency::try_join_ordered;
use paymaster_prices::math::convert_strk_to_token;
use paymaster_prices::TokenPrice;
use paymaster_starknet::constants::Token;
use paymaster_starknet::transaction::{Calls, ExecuteFromOutsideMessage, ExecuteFromOutsideParameters, PaymasterVersion, TokenTransfer};
use paymaster_starknet::{ChainID, ContractAddress};
use starknet::accounts::Account;
use starknet::core::types::{BroadcastedTransaction, Felt, TypedData};
use uuid::Uuid;

use crate::diagnostics::DiagnosticClient;
use crate::execution::deploy::DeploymentParameters;
use crate::execution::fee::{FeeAction, FeeEstimate};
use crate::execution::ExecutionParameters;
use crate::{Client, Error};

/// Paymaster transaction parameters to be used for building an executable transaction.
#[derive(Debug)]
pub struct Transaction {
    pub forwarder: ContractAddress,
    pub transaction: TransactionParameters,
    pub parameters: ExecutionParameters,
}

#[derive(Debug, Clone)]
pub enum TransactionParameters {
    Deploy { deployment: DeploymentParameters },
    Invoke { invoke: InvokeParameters },
    DeployAndInvoke { deployment: DeploymentParameters, invoke: InvokeParameters },
}

impl TransactionParameters {
    /// Newly deployed accounts have no on-chain version yet. Inspect their class instead.
    async fn resolve_version(&self, client: &Client) -> Result<PaymasterVersion, Error> {
        let user = self.user_address();
        match self {
            Self::Deploy { deployment } | Self::DeployAndInvoke { deployment, .. } if deployment.address == user => {
                client
                    .starknet
                    .resolve_paymaster_version_from_class(deployment.resolve_class_hash()?)
                    .await
            },
            _ => client.starknet.resolve_paymaster_version_from_account(user).await,
        }
    }

    /// Returns the calls corresponding to the transaction to be executed. In the case where
    /// the transaction it's a deploy-only, no calls are induced. Otherwise, the calls correspond
    /// to the invoke portion of the transaction.
    pub fn calls(&self) -> Calls {
        match self {
            TransactionParameters::Deploy { .. } => Calls::new(vec![]),
            TransactionParameters::Invoke { invoke } => invoke.calls.clone(),
            TransactionParameters::DeployAndInvoke { invoke, .. } => invoke.calls.clone(),
        }
    }

    pub fn user_address(&self) -> Felt {
        match self {
            TransactionParameters::Deploy { deployment } => deployment.address,
            TransactionParameters::Invoke { invoke } => invoke.user_address,
            TransactionParameters::DeployAndInvoke { invoke, .. } => invoke.user_address,
        }
    }
}

#[derive(Debug, Clone)]
pub struct InvokeParameters {
    pub user_address: Felt,
    pub calls: Calls,
}

pub(super) struct SimulationParameters {
    pub sender: Felt,
    pub nonce: Felt,
    pub tip: u64,
}

impl SimulationParameters {
    async fn fetch(client: &Client, sender: Felt, priority: crate::TipPriority) -> Result<Self, Error> {
        let (nonce, tip) = try_join_ordered(async { client.starknet.fetch_nonce(sender).await.map_err(Error::from) }, client.get_tip(priority)).await?;
        Ok(Self { sender, nonce, tip })
    }
}

impl Transaction {
    /// Estimate the transaction using the given [`client`]. This function first check is the transaction is
    /// valid which means that the time bounds, if they are set, are valid and that the transaction contains calls
    /// if it is an invoke. Then, it performs an estimate call on Starknet and return both the estimated fee and the
    /// suggested max fee. The former correspond to the actual value returned by Starknet while the latter corresponds
    /// to the fee that should be used to guarantee a valid execution.
    ///
    /// The client's `diagnostic_client` is used to extract and log diagnostic information from simulation errors.
    pub async fn estimate(self, client: &Client) -> Result<EstimatedTransaction, Error> {
        self.check_parameters_valid()?;

        let fee = self.estimate_fee(client).await?;
        Ok(self.with_fee(client, fee))
    }

    /// Build a signable transaction, resolving the account version during estimation.
    pub async fn estimate_and_resolve_version(self, client: &Client) -> Result<VersionedTransaction, Error> {
        self.check_parameters_valid()?;
        let (fee, version) = try_join_ordered(self.estimate_fee(client), self.transaction.resolve_version(client)).await?;
        Ok(self.with_fee(client, fee).with_version(version))
    }

    fn with_fee(self, client: &Client, fee_estimate: FeeEstimate) -> EstimatedTransaction {
        EstimatedTransaction {
            chain_id: *client.starknet.chain_id(),
            forwarder: self.forwarder,
            transaction: self.transaction,
            parameters: self.parameters,
            fee_estimate,
        }
    }

    async fn estimate_fee(&self, client: &Client) -> Result<FeeEstimate, Error> {
        let (transactions, token) = try_join_ordered(self.build_transactions(client), client.price.fetch_token(self.parameters.gas_token())).await?;

        let fee_estimate_result = client.starknet.estimate_transactions(&transactions).await;
        let estimated_fee_in_strk: u128 = match fee_estimate_result {
            Ok(estimates) => estimates.into_iter().map(|x| x.overall_fee).sum(),
            Err(e) => {
                // Extract diagnostic information from the failed simulation
                self.report_simulation_error(&client.diagnostic_client, &e).await;
                return Err(e.into());
            },
        };

        // TODO: update this
        let estimated_fee_in_strk = Felt::from(estimated_fee_in_strk);

        let estimated_fee_in_gas_token = convert_strk_to_token(&token, estimated_fee_in_strk, true)?;

        let suggested_max_fee_in_strk = self.compute_max_fee_in_strk(client, estimated_fee_in_strk).await?;
        let suggested_max_fee_in_gas_token = convert_strk_to_token(&token, suggested_max_fee_in_strk, true)?;

        Ok(FeeEstimate {
            gas_token_price_in_strk: token.price_in_strk,
            estimated_fee_in_strk,
            estimated_fee_in_gas_token,
            suggested_max_fee_in_strk,
            suggested_max_fee_in_gas_token,
        })
    }

    /// Analyzes a simulation error and logs diagnostic information.
    async fn report_simulation_error(&self, diagnostic_client: &DiagnosticClient, error: &paymaster_starknet::Error) {
        let calls = self.transaction.calls();
        let user_address = self.transaction.user_address();
        diagnostic_client.report(&calls, user_address, error.to_string()).await;
    }

    // Check that the transaction has valid time bounds and that it contains at least one call
    // if it has an invoke.
    fn check_parameters_valid(&self) -> Result<(), Error> {
        if !self.parameters.time_bounds().is_valid() {
            return Err(Error::InvalidTimeBound);
        }

        match &self.transaction {
            TransactionParameters::Deploy { .. } => Ok(()),

            TransactionParameters::Invoke { invoke } if invoke.calls.is_empty() => Err(Error::NoCalls),
            TransactionParameters::Invoke { .. } => Ok(()),

            TransactionParameters::DeployAndInvoke { invoke, .. } if invoke.calls.is_empty() => Err(Error::NoCalls),
            TransactionParameters::DeployAndInvoke { .. } => Ok(()),
        }
    }

    // Compute the max fee estimate that we will suggest to use to guarantee execution. This amount will be approved by the user but should be understood
    // as an upper bound on the real amount that will be paid. A second estimate will be done just before execution and this amount will be the one actually paid
    // so here we just need to ensure that the user has approved enough to compensate for the volatility.
    async fn compute_max_fee_in_strk(&self, client: &Client, base_estimate: Felt) -> Result<Felt, Error> {
        match &self.transaction {
            TransactionParameters::Deploy { .. } => Ok(client.compute_max_fee_in_strk(base_estimate)),
            TransactionParameters::Invoke { invoke } => {
                client
                    .compute_max_fee_with_overhead_in_strk(invoke.user_address, base_estimate)
                    .await
            },
            TransactionParameters::DeployAndInvoke { invoke, .. } => {
                client
                    .compute_max_fee_with_overhead_in_strk(invoke.user_address, base_estimate)
                    .await
            },
        }
    }

    // Convert the transaction into a Starknet transaction type to perform the estimate
    async fn build_transactions(&self, client: &Client) -> Result<Vec<BroadcastedTransaction>, Error> {
        let priority = self.parameters.tip();
        match &self.transaction {
            TransactionParameters::Invoke { invoke } => {
                let params = SimulationParameters::fetch(client, invoke.user_address, priority).await?;
                Ok(vec![self.build_invoke(params)])
            },
            TransactionParameters::Deploy { deployment } | TransactionParameters::DeployAndInvoke { deployment, .. } => {
                let sender = self.transaction.user_address();
                let deploy_params = SimulationParameters::fetch(client, client.estimate_account.address(), priority);
                let (params, invoke_nonce) = try_join_ordered(deploy_params, async {
                    if sender == deployment.address {
                        // The account only exists after the first transaction in the simulation.
                        Ok(Felt::ZERO)
                    } else {
                        client.starknet.fetch_nonce(sender).await
                    }
                })
                .await?;

                let deploy = deployment.build_transaction(&params);
                if matches!(self.transaction, TransactionParameters::Deploy { .. }) && self.parameters.fee_mode().is_sponsored() {
                    Ok(vec![deploy])
                } else {
                    Ok(vec![
                        deploy,
                        self.build_invoke(SimulationParameters {
                            sender,
                            nonce: invoke_nonce,
                            tip: params.tip,
                        }),
                    ])
                }
            },
        }
    }

    fn build_invoke(&self, params: SimulationParameters) -> BroadcastedTransaction {
        let calls = if self.parameters.fee_mode().is_sponsored() {
            self.build_sponsored_calls()
        } else {
            self.build_unsponsored_calls()
        };

        calls.as_transaction(params.sender, params.nonce, params.tip)
    }

    // Build the call for a sponsored transaction which means that we don't include the gas token transfer
    pub fn build_sponsored_calls(&self) -> Calls {
        self.transaction.calls()
    }

    // Build the call for an unsponsored transaction which means that we inject a transfer of the gas token
    // by the user to our forwarder
    pub fn build_unsponsored_calls(&self) -> Calls {
        let mut calls = self.transaction.calls();
        calls.push(TokenTransfer::new(self.parameters.gas_token(), self.forwarder, Felt::ONE).to_call());

        calls
    }
}

/// Paymaster transaction that has been estimated and whose version needs to be resolved to produce an executable
/// transaction
#[derive(Debug)]
pub struct EstimatedTransaction {
    chain_id: ChainID,
    forwarder: ContractAddress,
    pub transaction: TransactionParameters,
    pub parameters: ExecutionParameters,
    pub fee_estimate: FeeEstimate,
}

impl EstimatedTransaction {
    pub async fn resolve_version(self, client: &Client) -> Result<VersionedTransaction, Error> {
        let version = self.transaction.resolve_version(client).await?;
        Ok(self.with_version(version))
    }

    fn with_version(self, version: PaymasterVersion) -> VersionedTransaction {
        VersionedTransaction {
            chain_id: self.chain_id,
            forwarder: self.forwarder,
            version,
            transaction: self.transaction,
            parameters: self.parameters,
            fee_estimate: self.fee_estimate,
        }
    }
}

/// Paymaster transaction that is fully built and can be converted to an *execute_from_outside* message.
#[derive(Debug)]
pub struct VersionedTransaction {
    chain_id: ChainID,
    forwarder: Felt,
    pub version: PaymasterVersion,
    pub transaction: TransactionParameters,
    pub parameters: ExecutionParameters,
    pub fee_estimate: FeeEstimate,
}

impl VersionedTransaction {
    /// Convert the transaction into an *execute_from_outside* message that needs to be signed by the user.
    pub fn to_execute_from_outside(&self) -> ExecuteFromOutsideMessage {
        let calls = self.build_calls();

        ExecuteFromOutsideMessage::new(
            self.version,
            ExecuteFromOutsideParameters {
                chain_id: self.chain_id,
                caller: self.forwarder,
                nonce: Felt::from(Uuid::new_v4().to_u128_le()),
                calls,
                time_bounds: self.parameters.time_bounds(),
            },
        )
    }

    fn build_calls(&self) -> Calls {
        if self.parameters.fee_mode().is_sponsored() {
            self.build_sponsored_calls()
        } else {
            self.build_unsponsored_calls()
        }
    }

    // Build the call for a sponsored transaction which means that we don't include the gas token transfer
    pub fn build_sponsored_calls(&self) -> Calls {
        self.transaction.calls()
    }

    // Build the call for an unsponsored transaction which means that we inject a transfer of the gas token
    // by the user to our forwarder
    pub fn build_unsponsored_calls(&self) -> Calls {
        let mut calls = self.transaction.calls();
        calls.push(TokenTransfer::new(self.parameters.gas_token(), self.forwarder, self.fee_estimate.suggested_max_fee_in_gas_token).to_call());

        calls
    }
}

/// User calls to be included in a private transaction's execute_from_outside message.
#[derive(Debug)]
pub struct PrivateInvokeUserCalls {
    pub user_address: Felt,
    pub calls: Calls,
}

/// Paymaster transaction for private invoke flows that uses block gas prices instead of simulation.
#[derive(Debug)]
pub struct PrivateTransaction {
    pub forwarder: ContractAddress,
    pub parameters: ExecutionParameters,
    pub pool_fee_amount: u128,
    /// L2 gas overhead for privacy pool execution (proof verification, forwarder, etc.)
    pub privacy_gas_overhead: u64,
    pub user_calls: Option<PrivateInvokeUserCalls>,
}

/// Estimated private transaction with fee details and the fee action the user must approve.
#[derive(Debug)]
pub struct EstimatedPrivateTransaction {
    pub parameters: ExecutionParameters,
    pub fee_estimate: FeeEstimate,
    pub fee_action: FeeAction,
    pub typed_data: Option<TypedData>,
}

impl PrivateTransaction {
    /// Estimate the private transaction using real simulation for user calls
    /// and a fixed overhead for privacy pool execution (proof verification, forwarder).
    pub async fn estimate(self, client: &Client) -> Result<EstimatedPrivateTransaction, Error> {
        if !self.parameters.time_bounds().is_valid() {
            return Err(Error::InvalidTimeBound);
        }

        let gas_token = self.parameters.gas_token();
        let token = client.price.fetch_token(gas_token).await?;

        // Real estimate of user's calls via starknet_estimateFee
        let user_calls_fee: u128 = if let Some(ref user_calls) = self.user_calls {
            let mut estimate_calls = user_calls.calls.clone();
            estimate_calls.push(TokenTransfer::new(gas_token, self.forwarder, Felt::ONE).to_call());
            match client.estimate(&estimate_calls, self.parameters.tip()).await {
                Ok(estimated) => estimated.estimate().overall_fee,
                Err(e) => {
                    tracing::warn!("Failed to estimate user calls for private transaction, falling back to overhead only: {e}");
                    0
                },
            }
        } else {
            0
        };

        // Privacy pool overhead: proof verification, forwarder execution, execute_from_outside
        let gas_prices = client.starknet.fetch_block_gas_price().await?;
        let l2_gas_price = paymaster_starknet::math::felt_to_u128(gas_prices.l2_gas_price)?;
        let privacy_overhead = self.privacy_gas_overhead as u128 * l2_gas_price;

        let estimated_fee_in_strk = Felt::from(user_calls_fee + privacy_overhead);
        let estimated_fee_in_gas_token = convert_strk_to_token(&token, estimated_fee_in_strk, true)?;

        let total_fee_in_strk = estimated_fee_in_strk + Felt::from(self.pool_fee_amount);

        // The provider overhead on the pool fee covers STRK/gas-token price drift between build
        // and execute. When the user pays the pool fee in STRK, there is no drift to cover, so we
        // pass the raw pool fee through.
        let pool_fee_with_overhead = if gas_token == Token::STRK_ADDRESS {
            Felt::from(self.pool_fee_amount)
        } else {
            client.compute_paid_fee_in_strk(Felt::from(self.pool_fee_amount))
        };

        // Apply the max_fee multiplier only to the estimated gas fee (which can drift at execute time).
        // The pool fee is a fixed amount in STRK read from the pool, so we only add the smaller
        // provider overhead (or none, when gas_token == STRK) on top.
        let suggested_max_fee_in_strk = client.compute_max_fee_in_strk(estimated_fee_in_strk) + pool_fee_with_overhead;
        let suggested_max_fee_in_gas_token = convert_strk_to_token(&token, suggested_max_fee_in_strk, true)?;

        let fee_action = self.fee_action(&token, pool_fee_with_overhead, suggested_max_fee_in_gas_token)?;

        let typed_data = if let Some(user_calls) = self.user_calls {
            let version = client
                .starknet
                .resolve_paymaster_version_from_account(user_calls.user_address)
                .await?;
            let message = ExecuteFromOutsideMessage::new(
                version,
                ExecuteFromOutsideParameters {
                    chain_id: *client.starknet.chain_id(),
                    caller: self.forwarder,
                    nonce: Felt::from(Uuid::new_v4().to_u128_le()),
                    calls: user_calls.calls,
                    time_bounds: self.parameters.time_bounds(),
                },
            );
            Some(message.to_typed_data()?)
        } else {
            None
        };

        Ok(EstimatedPrivateTransaction {
            parameters: self.parameters,
            fee_estimate: FeeEstimate {
                gas_token_price_in_strk: token.price_in_strk,
                estimated_fee_in_strk: total_fee_in_strk,
                estimated_fee_in_gas_token,
                suggested_max_fee_in_strk,
                suggested_max_fee_in_gas_token,
            },
            fee_action,
            typed_data,
        })
    }

    /// What the user must withdraw to the forwarder, `pool_fee_with_overhead` being in STRK
    fn fee_action(&self, token: &TokenPrice, pool_fee_with_overhead: Felt, suggested_max_fee_in_gas_token: Felt) -> Result<FeeAction, Error> {
        let fee_mode = self.parameters.fee_mode();
        if fee_mode.is_pool_fee_sponsored() {
            return Ok(FeeAction::None);
        }

        let amount = if !fee_mode.is_sponsored() {
            suggested_max_fee_in_gas_token
        } else if self.pool_fee_amount > 0 {
            convert_strk_to_token(token, pool_fee_with_overhead, true)?
        } else {
            Felt::ZERO
        };

        Ok(FeeAction::Withdraw {
            recipient: self.forwarder,
            token: fee_mode.gas_token(),
            amount,
        })
    }
}

#[cfg(test)]
mod tests {
    use paymaster_starknet::transaction::{Calls, PaymasterVersion, TokenTransfer};
    use rand::Rng;
    use starknet::accounts::{Account, AccountFactory};
    use starknet::core::types::Felt;
    use starknet::macros::{felt, selector};

    use crate::execution::build::{InvokeParameters, Transaction, TransactionParameters};
    use crate::execution::deploy::DeploymentParameters;
    use crate::execution::{ExecutionParameters, FeeMode, TipPriority};
    use crate::testing::transaction::an_eth_transfer;
    use crate::testing::{StarknetTestEnvironment, TestEnvironment};

    fn rpc_configuration(address: std::net::SocketAddr) -> crate::Configuration {
        TestEnvironment::configuration_for(paymaster_starknet::Configuration {
            chain_id: paymaster_starknet::ChainID::Sepolia,
            endpoint: format!("http://{address}"),
            timeout: 3,
            fallbacks: vec![],
            max_l2_gas_amount: paymaster_starknet::default_max_l2_gas_amount(),
        })
    }

    #[tokio::test]
    async fn estimate_and_resolve_version_overlaps_simulation_and_interface_checks() {
        use jsonrpsee::server::ServerBuilder;
        use jsonrpsee::RpcModule;
        use serde_json::json;
        use tokio::sync::Barrier;

        let server = ServerBuilder::default().build("127.0.0.1:0").await.unwrap();
        let configuration = rpc_configuration(server.local_addr().unwrap());
        // Both interface checks and the fee simulation must start before any can finish.
        let mut rpc = RpcModule::new(Barrier::new(3));
        rpc.register_method("starknet_getNonce", |_, _, _| "0x1").unwrap();
        rpc.register_async_method("starknet_call", |params, barrier, _| async move {
            let call = params.parse::<serde_json::Value>().unwrap();
            if call["request"]["entry_point_selector"] == selector!("supports_interface").to_hex_string() {
                barrier.wait().await;
                json!(["0x1"])
            } else {
                json!([])
            }
        })
        .unwrap();
        rpc.register_async_method("starknet_estimateFee", |_, barrier, _| async move {
            barrier.wait().await;
            json!([{
                "l1_gas_consumed":"0x0", "l1_gas_price":"0x1",
                "l1_data_gas_consumed":"0x0", "l1_data_gas_price":"0x1",
                "l2_gas_consumed":"0x64", "l2_gas_price":"0x1", "overall_fee":"0x64", "unit":"FRI"
            }])
        })
        .unwrap();
        rpc.register_method("starknet_getBlockWithTxs", |_, _, _| {
            let gas = json!({"price_in_fri":"0x1", "price_in_wei":"0x1"});
            json!({
                "block_number":1, "transactions":[], "timestamp":1, "sequencer_address":"0x1",
                "l1_gas_price":gas, "l2_gas_price":gas, "l1_data_gas_price":gas,
                "l1_da_mode":"BLOB", "starknet_version":"0.14.0"
            })
        })
        .unwrap();
        let _server = server.start(rpc);
        let user = StarknetTestEnvironment::ACCOUNT_2.address;
        let transaction = Transaction {
            forwarder: StarknetTestEnvironment::FORWARDER,
            transaction: TransactionParameters::Invoke {
                invoke: InvokeParameters {
                    user_address: user,
                    calls: Calls::new(vec![an_eth_transfer(user, Felt::ONE)]),
                },
            },
            parameters: ExecutionParameters::V1 {
                fee_mode: FeeMode::Default {
                    gas_token: StarknetTestEnvironment::ETH,
                    tip: TipPriority::Custom(42),
                },
                time_bounds: None,
            },
        };
        let result = transaction
            .estimate_and_resolve_version(&crate::Client::new(&configuration))
            .await
            .unwrap();
        assert_eq!(result.version, PaymasterVersion::V2);
        assert_eq!(result.fee_estimate.estimated_fee_in_strk, Felt::from(100));
        assert_eq!(result.fee_estimate.suggested_max_fee_in_gas_token, Felt::from(300));
        assert_eq!(result.build_calls().len(), 2);
    }

    #[tokio::test]
    async fn deploy_and_invoke_reads_both_nonces_concurrently() {
        use jsonrpsee::server::ServerBuilder;
        use jsonrpsee::RpcModule;
        use starknet::core::types::BroadcastedTransaction;
        use tokio::sync::Barrier;

        let server = ServerBuilder::default().build("127.0.0.1:0").await.unwrap();
        let configuration = rpc_configuration(server.local_addr().unwrap());
        let mut rpc = RpcModule::new(Barrier::new(2));
        rpc.register_async_method("starknet_getNonce", |params, barrier, _| async move {
            // Neither request can complete if the two reads are serialized.
            let address = params
                .parse::<starknet::core::types::requests::GetNonceRequest>()
                .unwrap()
                .contract_address;
            barrier.wait().await;
            if address == StarknetTestEnvironment::ACCOUNT_1.address {
                "0x3"
            } else {
                "0x7"
            }
        })
        .unwrap();
        let _server = server.start(rpc);
        let user = StarknetTestEnvironment::ACCOUNT_2.address;
        let transaction = Transaction {
            forwarder: StarknetTestEnvironment::FORWARDER,
            transaction: TransactionParameters::DeployAndInvoke {
                deployment: DeploymentParameters {
                    version: 2,
                    address: Felt::ONE,
                    class_hash: Felt::ONE,
                    unique: Felt::ZERO,
                    salt: Felt::ZERO,
                    calldata: vec![],
                    sigdata: None,
                },
                invoke: InvokeParameters {
                    user_address: user,
                    calls: Calls::new(vec![an_eth_transfer(user, Felt::ONE)]),
                },
            },
            parameters: ExecutionParameters::V1 {
                fee_mode: FeeMode::Default {
                    gas_token: StarknetTestEnvironment::ETH,
                    tip: TipPriority::Custom(42),
                },
                time_bounds: None,
            },
        };

        let transactions = transaction
            .build_transactions(&crate::Client::new(&configuration))
            .await
            .unwrap();
        let [BroadcastedTransaction::Invoke(deploy), BroadcastedTransaction::Invoke(invoke)] = transactions.as_slice() else {
            panic!("expected deployment followed by invocation");
        };
        let deploy = &deploy.broadcasted_invoke_txn_v3;
        let invoke = &invoke.broadcasted_invoke_txn_v3;
        assert_eq!(
            (deploy.sender_address, deploy.nonce, deploy.tip),
            (configuration.estimate_account.address, Felt::from(3), 42)
        );
        assert_eq!((invoke.sender_address, invoke.nonce, invoke.tip), (user, Felt::from(7), 42));
    }

    // TODO: enable when we can fix starknet image
    #[ignore]
    #[tokio::test]
    async fn build_invoke_works_properly() {
        let test = TestEnvironment::new().await;
        let account = test.starknet.initialize_account(&StarknetTestEnvironment::ACCOUNT_ARGENT_1);

        let transaction = Transaction {
            forwarder: StarknetTestEnvironment::FORWARDER,
            transaction: TransactionParameters::Invoke {
                invoke: InvokeParameters {
                    user_address: account.address(),
                    calls: Calls::new(vec![an_eth_transfer(account.address(), Felt::from(42))]),
                },
            },
            parameters: ExecutionParameters::V1 {
                fee_mode: FeeMode::Default {
                    gas_token: StarknetTestEnvironment::ETH,
                    tip: TipPriority::Normal,
                },
                time_bounds: None,
            },
        };

        let client = test.default_client();

        let estimated_transaction = transaction.estimate(&client).await.unwrap();
        let result = estimated_transaction.resolve_version(&client).await.unwrap();

        assert_eq!(result.forwarder, StarknetTestEnvironment::FORWARDER);
        assert_eq!(result.version, PaymasterVersion::V2);

        let calls = result.build_calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].to, StarknetTestEnvironment::ETH);
        assert_eq!(calls[0].selector, selector!("transfer"));
        assert_eq!(calls[0].calldata, vec![account.address(), Felt::from(42), Felt::ZERO]);

        assert_eq!(calls[1].to, StarknetTestEnvironment::ETH);
        assert_eq!(calls[1].selector, selector!("transfer"));
        assert_eq!(calls[1].calldata, vec![StarknetTestEnvironment::FORWARDER, felt!("0xe38f9fc02c000"), Felt::ZERO]);
    }

    // TODO: enable when we can fix starknet image
    #[ignore]
    #[tokio::test]
    async fn build_deploy_works_properly() {
        let test = TestEnvironment::new().await;
        let account = test.starknet.initialize_account(&StarknetTestEnvironment::ACCOUNT_1);
        let new_account = test.starknet.initialize_argent_account(Felt::ONE).await;

        let salt = Felt::from(rand::rng().random_range(1..1_000_000_000));
        let new_account_address = new_account.deploy_v3(salt).address();

        test.starknet
            .transfer_token(&account, &TokenTransfer::new(StarknetTestEnvironment::ETH, new_account_address, Felt::ONE))
            .await;

        let transaction = Transaction {
            forwarder: StarknetTestEnvironment::FORWARDER,
            transaction: TransactionParameters::Deploy {
                deployment: DeploymentParameters {
                    version: 2,
                    address: new_account_address,
                    class_hash: new_account.class_hash(),
                    unique: Felt::ZERO,
                    salt,
                    calldata: new_account.calldata(),
                    sigdata: None,
                },
            },
            parameters: ExecutionParameters::V1 {
                fee_mode: FeeMode::Default {
                    gas_token: StarknetTestEnvironment::ETH,
                    tip: TipPriority::Normal,
                },
                time_bounds: None,
            },
        };

        let client = test.default_client();

        let estimated_transaction = transaction.estimate(&client).await.unwrap();
        let result = estimated_transaction.resolve_version(&client).await.unwrap();

        assert_eq!(result.forwarder, StarknetTestEnvironment::FORWARDER);
        assert_eq!(result.version, PaymasterVersion::V2);

        let calls = result.build_calls();
        assert_eq!(calls.len(), 1);

        assert_eq!(calls[0].to, StarknetTestEnvironment::ETH);
        assert_eq!(calls[0].selector, selector!("transfer"));
        assert_eq!(calls[0].calldata, vec![StarknetTestEnvironment::FORWARDER, felt!("0x180fe9bc2e4000"), Felt::ZERO]);
    }

    // TODO: enable when we can fix starknet image
    #[ignore]
    #[tokio::test]
    async fn build_deploy_sponsored_works_properly() {
        let test = TestEnvironment::new().await;
        let account = test.starknet.initialize_account(&StarknetTestEnvironment::ACCOUNT_1);
        let new_account = test.starknet.initialize_argent_account(Felt::ONE).await;

        let salt = Felt::from(rand::rng().random_range(1..1_000_000_000));
        let new_account_address = new_account.deploy_v3(salt).address();

        test.starknet
            .transfer_token(&account, &TokenTransfer::new(StarknetTestEnvironment::ETH, new_account_address, Felt::ONE))
            .await;

        let transaction = Transaction {
            forwarder: StarknetTestEnvironment::FORWARDER,
            transaction: TransactionParameters::Deploy {
                deployment: DeploymentParameters {
                    version: 2,
                    address: new_account_address,
                    class_hash: new_account.class_hash(),
                    unique: Felt::ZERO,
                    salt,
                    calldata: new_account.calldata(),
                    sigdata: None,
                },
            },
            parameters: ExecutionParameters::V1 {
                fee_mode: FeeMode::Sponsored {
                    pool_fee: None,
                    tip: TipPriority::Normal,
                },
                time_bounds: None,
            },
        };

        let client = test.default_client();

        let estimated_transaction = transaction.estimate(&client).await.unwrap();
        let result = estimated_transaction.resolve_version(&client).await.unwrap();

        assert_eq!(result.forwarder, StarknetTestEnvironment::FORWARDER);
        assert_eq!(result.version, PaymasterVersion::V2);

        let calls = result.build_calls();
        assert_eq!(calls.len(), 0);
    }

    // TODO: enable when we can fix starknet image
    #[ignore]
    #[tokio::test]
    async fn estimate_deploy_and_invoke_same_contract_works_properly() {
        let test = TestEnvironment::new().await;
        let account = test.starknet.initialize_account(&StarknetTestEnvironment::ACCOUNT_1);
        let new_account = test.starknet.initialize_argent_account(Felt::ONE).await;

        let salt = Felt::from(rand::rng().random_range(1..1_000_000_000));
        let new_account_address = new_account.deploy_v3(salt).address();

        test.starknet
            .transfer_token(&account, &TokenTransfer::new(StarknetTestEnvironment::ETH, new_account_address, Felt::ONE))
            .await;

        let transaction = Transaction {
            forwarder: StarknetTestEnvironment::FORWARDER,
            transaction: TransactionParameters::DeployAndInvoke {
                deployment: DeploymentParameters {
                    version: 2,
                    address: new_account_address,
                    class_hash: new_account.class_hash(),
                    unique: Felt::ZERO,
                    salt,
                    calldata: new_account.calldata(),
                    sigdata: None,
                },
                invoke: InvokeParameters {
                    user_address: new_account_address,
                    calls: Calls::new(vec![an_eth_transfer(account.address(), Felt::ZERO)]),
                },
            },
            parameters: ExecutionParameters::V1 {
                fee_mode: FeeMode::Default {
                    gas_token: StarknetTestEnvironment::ETH,
                    tip: TipPriority::Normal,
                },
                time_bounds: None,
            },
        };

        let client = test.default_client();

        let estimated_transaction = transaction.estimate(&client).await.unwrap();
        let result = estimated_transaction.resolve_version(&client).await.unwrap();

        assert_eq!(result.forwarder, StarknetTestEnvironment::FORWARDER);
        assert_eq!(result.version, PaymasterVersion::V2);

        let calls = result.build_calls();

        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].to, StarknetTestEnvironment::ETH);
        assert_eq!(calls[0].selector, selector!("transfer"));
        assert_eq!(calls[0].calldata, vec![account.address(), Felt::ZERO, Felt::ZERO]);

        assert_eq!(calls[1].to, StarknetTestEnvironment::ETH);
        assert_eq!(calls[1].selector, selector!("transfer"));
        assert_eq!(calls[1].calldata, vec![StarknetTestEnvironment::FORWARDER, felt!("0x1b6253b33b4000"), Felt::ZERO]);
    }

    // TODO: enable when we can fix starknet image
    #[ignore]
    #[tokio::test]
    async fn estimate_deploy_and_invoke_works_properly() {
        let test = TestEnvironment::new().await;
        let account_1 = test.starknet.initialize_account(&StarknetTestEnvironment::ACCOUNT_1);
        let account_2 = test.starknet.initialize_account(&StarknetTestEnvironment::ACCOUNT_ARGENT_1);
        let new_account = test.starknet.initialize_argent_account(Felt::ONE).await;

        let salt = Felt::from(rand::rng().random_range(1..1_000_000_000));
        let new_account_address = new_account.deploy_v3(salt).address();

        test.starknet
            .transfer_token(&account_1, &TokenTransfer::new(StarknetTestEnvironment::ETH, new_account_address, Felt::ONE))
            .await;

        let transaction = Transaction {
            forwarder: StarknetTestEnvironment::FORWARDER,
            transaction: TransactionParameters::DeployAndInvoke {
                deployment: DeploymentParameters {
                    version: 2,
                    address: new_account_address,
                    class_hash: new_account.class_hash(),
                    unique: Felt::ZERO,
                    salt,
                    calldata: new_account.calldata(),
                    sigdata: None,
                },
                invoke: InvokeParameters {
                    user_address: account_2.address(),
                    calls: Calls::new(vec![an_eth_transfer(account_2.address(), Felt::ZERO)]),
                },
            },
            parameters: ExecutionParameters::V1 {
                fee_mode: FeeMode::Default {
                    gas_token: StarknetTestEnvironment::ETH,
                    tip: TipPriority::Normal,
                },
                time_bounds: None,
            },
        };

        let client = test.default_client();

        let estimated_transaction = transaction.estimate(&client).await.unwrap();
        let result = estimated_transaction.resolve_version(&client).await.unwrap();

        assert_eq!(result.forwarder, StarknetTestEnvironment::FORWARDER);
        assert_eq!(result.version, PaymasterVersion::V2);

        let calls = result.build_calls();

        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].to, StarknetTestEnvironment::ETH);
        assert_eq!(calls[0].selector, selector!("transfer"));
        assert_eq!(calls[0].calldata, vec![account_2.address(), Felt::ZERO, Felt::ZERO]);

        assert_eq!(calls[1].to, StarknetTestEnvironment::ETH);
        assert_eq!(calls[1].selector, selector!("transfer"));
        assert_eq!(calls[1].calldata, vec![StarknetTestEnvironment::FORWARDER, felt!("0x1b6253b33b4000"), Felt::ZERO]);
    }

    mod fee_action {
        use paymaster_prices::TokenPrice;
        use paymaster_starknet::constants::Token;
        use starknet::core::types::Felt;
        use starknet::macros::felt;

        use crate::execution::build::PrivateTransaction;
        use crate::execution::{ExecutionParameters, FeeAction, FeeMode, PoolFee, TipPriority};

        const FORWARDER: Felt = felt!("0xf0");
        const POOL_FEE: u128 = 4_000_000_000_000_000_000;
        const SUGGESTED_MAX_FEE: Felt = felt!("0x1234");

        // 1 ETH = 2 STRK, so amounts in STRK are halved
        fn eth() -> TokenPrice {
            TokenPrice {
                address: Token::ETH_ADDRESS,
                decimals: 18,
                price_in_strk: Felt::from(2_000_000_000_000_000_000u128),
            }
        }

        fn transaction(fee_mode: FeeMode, pool_fee_amount: u128) -> PrivateTransaction {
            PrivateTransaction {
                forwarder: FORWARDER,
                parameters: ExecutionParameters::V1 { fee_mode, time_bounds: None },
                pool_fee_amount,
                privacy_gas_overhead: 0,
                user_calls: None,
            }
        }

        fn sponsored(pool_fee: PoolFee) -> FeeMode {
            FeeMode::Sponsored {
                pool_fee: Some(pool_fee),
                tip: TipPriority::Normal,
            }
        }

        #[test]
        fn should_be_none_when_sponsor_pays_pool_fee() {
            let transaction = transaction(sponsored(PoolFee::Sponsor), POOL_FEE);

            let fee_action = transaction.fee_action(&eth(), Felt::from(POOL_FEE), SUGGESTED_MAX_FEE).unwrap();

            assert_eq!(fee_action, FeeAction::None);
        }

        #[test]
        fn should_withdraw_pool_fee_in_chosen_token_when_user_pays_pool_fee() {
            let transaction = transaction(sponsored(PoolFee::User { token: Token::ETH_ADDRESS }), POOL_FEE);

            let fee_action = transaction.fee_action(&eth(), Felt::from(POOL_FEE), SUGGESTED_MAX_FEE).unwrap();

            assert_eq!(
                fee_action,
                FeeAction::Withdraw {
                    recipient: FORWARDER,
                    token: Token::ETH_ADDRESS,
                    amount: Felt::from(POOL_FEE / 2),
                }
            );
        }

        #[test]
        fn should_withdraw_zero_when_pool_has_no_fee() {
            let transaction = transaction(sponsored(PoolFee::User { token: Token::ETH_ADDRESS }), 0);

            let fee_action = transaction.fee_action(&eth(), Felt::ZERO, SUGGESTED_MAX_FEE).unwrap();

            assert_eq!(
                fee_action,
                FeeAction::Withdraw {
                    recipient: FORWARDER,
                    token: Token::ETH_ADDRESS,
                    amount: Felt::ZERO,
                }
            );
        }

        #[test]
        fn should_withdraw_suggested_max_fee_when_gasless() {
            let gasless = FeeMode::Default {
                gas_token: Token::ETH_ADDRESS,
                tip: TipPriority::Normal,
            };
            let transaction = transaction(gasless, POOL_FEE);

            let fee_action = transaction.fee_action(&eth(), Felt::from(POOL_FEE), SUGGESTED_MAX_FEE).unwrap();

            assert_eq!(
                fee_action,
                FeeAction::Withdraw {
                    recipient: FORWARDER,
                    token: Token::ETH_ADDRESS,
                    amount: SUGGESTED_MAX_FEE,
                }
            );
        }
    }
}
