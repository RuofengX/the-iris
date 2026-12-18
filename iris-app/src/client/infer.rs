//! infer 客户端：卡片增删改查（`/cards`）、健康检查与 A2A 卡片/客户端构造。
//!
//! A2A 的协议类型、卡片解析与传输协商全部复用上游（`a2a-client-lf` 与
//! `core::a2a`）；这里只把 HTTP 错误信封折成一句话。

use std::sync::Arc;

use a2a::AgentCard;
use a2a_client::{A2AClient, Transport};
use reqwest::Method;
use serde_json::Value;

use crate::model::CardSpec;

/// infer 对外 HTTP 入口的客户端。
#[derive(Clone)]
pub struct InferClient {
    base: String,
    token: Option<String>,
    http: reqwest::Client,
}

impl InferClient {
    /// 构造客户端（不联网）。
    pub fn new(base: impl Into<String>, token: Option<String>) -> Self {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            base: base.into().trim_end_matches('/').to_string(),
            token: token.filter(|token| !token.trim().is_empty()),
            http,
        }
    }

    /// 入口基址。
    pub fn base(&self) -> &str {
        &self.base
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    fn request(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
        let builder = self.http.request(method, self.url(path));
        match &self.token {
            Some(token) => builder.bearer_auth(token),
            None => builder,
        }
    }

    async fn failure(response: reqwest::Response) -> String {
        let status = response.status().as_u16();
        let text = response.text().await.unwrap_or_default();
        let message = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|value| {
                value
                    .get("error")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .filter(|message| !message.is_empty())
            .unwrap_or_else(|| text.trim().to_string());
        if message.is_empty() {
            format!("HTTP {status}")
        } else {
            format!("HTTP {status}：{message}")
        }
    }

    /// `/healthz` 是否返回成功（不要求 token）。
    pub async fn health(&self) -> bool {
        self.http
            .get(self.url("/healthz"))
            .send()
            .await
            .map(|response| response.status().is_success())
            .unwrap_or(false)
    }

    /// 列出卡片（`GET /cards`）。
    pub async fn list_cards(&self) -> Result<Vec<CardSpec>, String> {
        let response = self
            .request(Method::GET, "/cards")
            .send()
            .await
            .map_err(|error| format!("请求 /cards 失败：{error}"))?;
        if !response.status().is_success() {
            return Err(Self::failure(response).await);
        }
        response
            .json::<Vec<CardSpec>>()
            .await
            .map_err(|error| format!("解析卡片列表失败：{error}"))
    }

    /// 新建卡片（`POST /cards`）。
    pub async fn create_card(&self, card: &CardSpec) -> Result<CardSpec, String> {
        card.validate()?;
        let response = self
            .request(Method::POST, "/cards")
            .json(card)
            .send()
            .await
            .map_err(|error| format!("发送 /cards 失败：{error}"))?;
        if !response.status().is_success() {
            return Err(Self::failure(response).await);
        }
        response
            .json::<CardSpec>()
            .await
            .map_err(|error| format!("解析新建卡片失败：{error}"))
    }

    /// 覆盖卡片（`PUT /cards/{id}`）；载荷里的 id 总是被路径 id 覆盖。
    pub async fn update_card(
        &self,
        original_id: &str,
        card: &CardSpec,
    ) -> Result<CardSpec, String> {
        let mut payload = card.clone();
        payload.id = original_id.to_string();
        payload.validate()?;
        let response = self
            .request(Method::PUT, &format!("/cards/{original_id}"))
            .json(&payload)
            .send()
            .await
            .map_err(|error| format!("发送 /cards/{original_id} 失败：{error}"))?;
        if !response.status().is_success() {
            return Err(Self::failure(response).await);
        }
        response
            .json::<CardSpec>()
            .await
            .map_err(|error| format!("解析更新后卡片失败：{error}"))
    }

    /// 删除卡片（`DELETE /cards/{id}`）。
    pub async fn delete_card(&self, id: &str) -> Result<(), String> {
        let response = self
            .request(Method::DELETE, &format!("/cards/{id}"))
            .send()
            .await
            .map_err(|error| format!("发送 DELETE /cards/{id} 失败：{error}"))?;
        if !response.status().is_success() {
            return Err(Self::failure(response).await);
        }
        Ok(())
    }

    /// 取根卡片（指向默认智能体）。
    pub async fn root_card(&self) -> Result<AgentCard, String> {
        core::a2a::resolve_card(&self.base, self.token.as_deref())
            .await
            .map_err(|error| format!("取根卡片失败：{}", error.message))
    }

    /// 取指定卡片的 `AgentCard`。
    pub async fn agent_card(&self, id: &str) -> Result<AgentCard, String> {
        let base = format!("{}/agents/{id}", self.base);
        core::a2a::resolve_card(&base, self.token.as_deref())
            .await
            .map_err(|error| format!("取卡片 {id} 失败：{}", error.message))
    }

    /// 按卡片建立官方 A2A 客户端（自动携带 Bearer token）。
    pub async fn client_for(
        &self,
        card: &AgentCard,
    ) -> Result<Arc<A2AClient<Box<dyn Transport>>>, String> {
        core::a2a::client_from_card(card, self.token.as_deref())
            .await
            .map(Arc::new)
            .map_err(|error| format!("建立 A2A 客户端失败：{}", error.message))
    }
}
