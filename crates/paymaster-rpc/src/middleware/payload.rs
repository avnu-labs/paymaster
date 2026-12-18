use std::borrow::Cow;
use std::future::Future;

use jsonrpsee::core::middleware::{Batch, BatchEntry, Notification, RpcServiceT};
use jsonrpsee::types::Request;

/// Accept raw HTTP object parameters alongside positional RPC client calls.
#[derive(Clone)]
pub struct PayloadFormatter<S> {
    service: S,
}

impl<S> PayloadFormatter<S> {
    pub fn new(service: S) -> Self {
        Self { service }
    }

    fn wrap_parameters(request: &mut Request<'_>) {
        let Some(params) = request.params.as_ref() else {
            return;
        };

        let payload = params.get();
        if payload.starts_with("[") && payload.ends_with("]") {
            return;
        }

        // Otherwise wrap payload into array
        let Ok(payload) = serde_json::value::to_raw_value(&[params]) else {
            return;
        };

        request.params = Some(Cow::Owned(payload));
    }
}

impl<S: RpcServiceT> RpcServiceT for PayloadFormatter<S> {
    type MethodResponse = S::MethodResponse;
    type NotificationResponse = S::NotificationResponse;
    type BatchResponse = S::BatchResponse;

    fn call<'a>(&self, mut request: Request<'a>) -> impl Future<Output = Self::MethodResponse> + Send + 'a {
        Self::wrap_parameters(&mut request);
        self.service.call(request)
    }

    fn batch<'a>(&self, mut requests: Batch<'a>) -> impl Future<Output = Self::BatchResponse> + Send + 'a {
        for entry in requests.iter_mut() {
            if let Ok(BatchEntry::Call(request)) = entry {
                Self::wrap_parameters(request);
            }
        }
        self.service.batch(requests)
    }

    fn notification<'a>(&self, notification: Notification<'a>) -> impl Future<Output = Self::NotificationResponse> + Send + 'a {
        self.service.notification(notification)
    }
}

#[cfg(test)]
mod tests {
    use jsonrpsee::core::client::ClientT;
    use jsonrpsee::core::middleware::RpcServiceBuilder;
    use jsonrpsee::core::params::{BatchRequestBuilder, ObjectParams};
    use jsonrpsee::http_client::HttpClient;
    use jsonrpsee::server::ServerBuilder;
    use jsonrpsee::{rpc_params, RpcModule};
    use serde_json::{json, Value};

    use super::PayloadFormatter;

    #[tokio::test]
    async fn accepts_object_and_positional_params_in_single_and_batch_calls() {
        let server = ServerBuilder::default()
            .set_rpc_middleware(RpcServiceBuilder::new().layer_fn(PayloadFormatter::new))
            .build("127.0.0.1:0")
            .await
            .unwrap();
        let client = HttpClient::builder()
            .build(format!("http://{}", server.local_addr().unwrap()))
            .unwrap();
        let mut module = RpcModule::new(());
        module.register_method("echo", |params, _, _| params.one::<Value>()).unwrap();
        let handle = server.start(module);

        let mut object = ObjectParams::new();
        object.insert("amount", 42).unwrap();
        let expected = json!({"amount": 42});
        let single: Value = client.request("echo", object.clone()).await.unwrap();
        assert_eq!(single, expected);

        let mut batch = BatchRequestBuilder::new();
        batch.insert("echo", object).unwrap();
        batch.insert("echo", rpc_params![7]).unwrap();
        let result = client.batch_request::<Value>(batch).await.unwrap();
        assert_eq!(result.into_ok().unwrap().collect::<Vec<_>>(), [expected, json!(7)]);
        handle.stop().unwrap();
    }
}
