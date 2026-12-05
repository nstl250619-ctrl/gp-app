//! ZCode 适配器：读写 `~/.zcode/v2/provider_config.json`（多模型，OpenAI Chat Completions 协议）。
//!
//! 实测结构（v2，2026-12）：
//! ```text
//! config.providerOrder[]                        供应商展示顺序
//! config.providerConfigRules.providerRules[]    供应商定义
//!     { providerId, providerName, config: { group, access{type,apiKey},
//!                                          api{type,baseUrl}, personalModelIds[], modelOrder[] } }
//! config.modelConfigRules.providerModelRules[]  模型能力规则
//!     { modelId, providerId, config: { enabled, properties, optionSpecs } }
//! ```
//!
//! 写入为定向合并：只维护 `providerId = greenpool` 的供应商及其名下模型规则，
//! 用户自建供应商（如 new-provider）与其它模型规则原样保留。

use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use crate::config;
use crate::error::{AppError, AppResult};
use crate::fs_atomic;

use super::types::{ApplyResult, DetectResult, DiffRow, InstallPlan, ModelSeed, WriteInput};

const PROVIDER_ID: &str = "greenpool";
const PROVIDER_NAME: &str = "GreenPool";
/// ZCode 侧的分组标识（实测自带供应商用 standard-personal）。
const PROVIDER_GROUP: &str = "standard-personal";
/// ZCode 的 OpenAI 兼容协议类型名（写别的值 ZCode 不识别）。
const API_TYPE: &str = "openai-chat-completions";

pub struct ZCodeAdapter {
    candidates: fn() -> Vec<PathBuf>,
}

impl ZCodeAdapter {
    pub fn new() -> Self {
        Self { candidates: config::zcode_candidate_paths }
    }

    fn existing_path(&self, custom: Option<&Path>) -> Option<PathBuf> {
        match custom {
            Some(p) => Some(p.to_path_buf()),
            None => (self.candidates)().into_iter().find(|p| p.exists()),
        }
    }

    /// 托管判定：存在 greenpool 供应商，且它的 baseUrl 指向绿池。
    fn is_managed(v: &Value) -> bool {
        Self::provider_of(v)
            .and_then(|p| p.pointer("/config/api/baseUrl"))
            .and_then(|u| u.as_str())
            .map(|u| u.contains("greenpool"))
            .unwrap_or(false)
    }

    fn provider_of(v: &Value) -> Option<&Value> {
        v.pointer("/config/providerConfigRules/providerRules")?
            .as_array()?
            .iter()
            .find(|r| r.get("providerId").and_then(|x| x.as_str()) == Some(PROVIDER_ID))
    }

    fn base_url_of(v: &Value) -> Option<&str> {
        Self::provider_of(v)?.pointer("/config/api/baseUrl")?.as_str()
    }

    fn key_of(v: &Value) -> Option<&str> {
        Self::provider_of(v)?.pointer("/config/access/apiKey")?.as_str()
    }

    fn models_of(v: &Value) -> Vec<String> {
        Self::provider_of(v)
            .and_then(|p| p.pointer("/config/personalModelIds"))
            .and_then(|m| m.as_array())
            .map(|arr| arr.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
            .unwrap_or_default()
    }

    /// ZCode 的 baseUrl 要带 /v1（实测同款写法）。
    fn endpoint(base_url: &str) -> String {
        format!("{}/v1", base_url.trim_end_matches('/'))
    }
}

impl Default for ZCodeAdapter {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// JSON 结构辅助：缺失即补空对象/空数组，类型不对就地重建（只影响托管字段所在层级）
// ---------------------------------------------------------------------------

fn ensure_object<'a>(v: &'a mut Value, key: &str) -> &'a mut Value {
    if !v.is_object() {
        *v = Value::Object(Map::new());
    }
    let obj = v.as_object_mut().expect("checked above");
    if !obj.get(key).map(Value::is_object).unwrap_or(false) {
        obj.insert(key.to_string(), Value::Object(Map::new()));
    }
    obj.get_mut(key).expect("just inserted")
}

fn ensure_array<'a>(v: &'a mut Value, key: &str) -> &'a mut Vec<Value> {
    if !v.is_object() {
        *v = Value::Object(Map::new());
    }
    let obj = v.as_object_mut().expect("checked above");
    if !obj.get(key).map(Value::is_array).unwrap_or(false) {
        obj.insert(key.to_string(), Value::Array(Vec::new()));
    }
    obj.get_mut(key).expect("just inserted").as_array_mut().expect("just inserted")
}

fn put(obj: &mut Value, key: &str, val: Value) {
    obj.as_object_mut().expect("object").insert(key.to_string(), val);
}

/// 默认模型能力：ZCode 要求 properties 齐备才允许选用该模型。
/// 取值与 ZCode 自带 deepseek 供应商条目一致（同一上游，能力相同）。
fn default_properties() -> Value {
    json!({
        "contextWindow": 1000000,
        "inputFormat": { "supportsVideo": true, "supportsPdf": true },
        "supportsJsonSchemaOutput": true,
        "supportsNativeWebSearch": true,
        "supportsMidConversationSystem": true
    })
}

fn default_option_specs() -> Value {
    json!({ "maxOutputTokens": { "max": 38400 } })
}

/// 写入 greenpool 供应商本体（顺序、供应商定义、模型清单）。
fn upsert_provider(root: &mut Value, input: &WriteInput, model_ids: &[String]) {
    let endpoint = ZCodeAdapter::endpoint(&input.base_url);
    let cfg = ensure_object(root, "config");

    {
        let order = ensure_array(cfg, "providerOrder");
        if !order.iter().any(|x| x.as_str() == Some(PROVIDER_ID)) {
            order.push(json!(PROVIDER_ID));
        }
    }

    let pcr = ensure_object(cfg, "providerConfigRules");
    let rules = ensure_array(pcr, "providerRules");
    let idx = match rules
        .iter()
        .position(|r| r.get("providerId").and_then(|x| x.as_str()) == Some(PROVIDER_ID))
    {
        Some(i) => i,
        None => {
            rules.push(json!({ "providerId": PROVIDER_ID, "providerName": PROVIDER_NAME, "config": {} }));
            rules.len() - 1
        }
    };

    let provider = &mut rules[idx];
    put(provider, "providerId", json!(PROVIDER_ID));
    put(provider, "providerName", json!(PROVIDER_NAME));

    let pconf = ensure_object(provider, "config");
    put(pconf, "group", json!(PROVIDER_GROUP));

    let access = ensure_object(pconf, "access");
    put(access, "type", json!("api-key"));
    put(access, "apiKey", json!(input.api_key));

    let api = ensure_object(pconf, "api");
    put(api, "type", json!(API_TYPE));
    put(api, "baseUrl", json!(endpoint));

    put(pconf, "personalModelIds", json!(model_ids));
    put(pconf, "modelOrder", json!(model_ids));
}

/// 写入 greenpool 名下的模型规则：本次选中的逐个启用，未选中的旧条目移除。
fn upsert_model_rules(root: &mut Value, model_ids: &[String], seeds: &[ModelSeed]) {
    let cfg = ensure_object(root, "config");
    let mcr = ensure_object(cfg, "modelConfigRules");
    let rules = ensure_array(mcr, "providerModelRules");

    // 能力模板：同 modelId 的既有条目（任意供应商）优先，保证与用户在 ZCode 里配过的一致。
    let templates: Vec<(String, Value, Value)> = rules
        .iter()
        .filter_map(|r| {
            let id = r.get("modelId").and_then(|x| x.as_str())?.to_string();
            let props = r.pointer("/config/properties").cloned();
            let opts = r.pointer("/config/optionSpecs").cloned();
            Some((id, props.unwrap_or_else(default_properties), opts.unwrap_or_else(default_option_specs)))
        })
        .collect();

    // 本次未选中的旧 greenpool 模型规则直接摘掉，避免 ZCode 里残留孤儿条目。
    rules.retain(|r| {
        let is_mine = r.get("providerId").and_then(|x| x.as_str()) == Some(PROVIDER_ID);
        if !is_mine {
            return true;
        }
        let mid = r.get("modelId").and_then(|x| x.as_str()).unwrap_or_default();
        model_ids.iter().any(|m| m == mid)
    });

    for seed in seeds {
        let mid = seed.id.as_str();
        let existing = rules.iter_mut().find(|r| {
            r.get("providerId").and_then(|x| x.as_str()) == Some(PROVIDER_ID)
                && r.get("modelId").and_then(|x| x.as_str()) == Some(mid)
        });
        match existing {
            // 已有条目：只确保启用，保留用户/旧版写下的能力参数
            Some(rule) => {
                let conf = ensure_object(rule, "config");
                put(conf, "enabled", json!(true));
            }
            None => {
                let (props, opts) = templates
                    .iter()
                    .find(|(id, _, _)| id == mid)
                    .map(|(_, p, o)| (p.clone(), o.clone()))
                    .unwrap_or_else(|| (default_properties(), default_option_specs()));
                rules.push(json!({
                    "modelId": mid,
                    "providerId": PROVIDER_ID,
                    "config": { "enabled": true, "properties": props, "optionSpecs": opts }
                }));
            }
        }
    }
}

impl super::ConfigAdapter for ZCodeAdapter {
    fn id(&self) -> &'static str {
        "zcode"
    }

    fn display_name(&self) -> &'static str {
        "ZCode"
    }

    fn detect(&self, custom_path: Option<&Path>) -> AppResult<DetectResult> {
        let (path, detected) = match custom_path {
            Some(p) => (Some(p.to_path_buf()), p.exists()),
            None => {
                let p = (self.candidates)().into_iter().find(|p| p.exists());
                (p.clone(), p.is_some())
            }
        };
        let has_managed = match &path {
            Some(p) if p.exists() => fs_atomic::read_string(p)
                .ok()
                .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                .map(|v| Self::is_managed(&v))
                .unwrap_or(false),
            _ => false,
        };
        Ok(DetectResult {
            target: "zcode".into(),
            display_name: self.display_name().into(),
            path: path.as_ref().map(|p| p.display().to_string()),
            detected,
            has_managed_entry: has_managed,
        })
    }

    fn plan(
        &self,
        input: &WriteInput,
        seeds: &[ModelSeed],
        custom_path: Option<&Path>,
    ) -> AppResult<InstallPlan> {
        let path = self.existing_path(custom_path).ok_or(AppError::TargetNotFound)?;
        let raw = fs_atomic::read_string(&path)?;
        let current: Value =
            serde_json::from_str(&raw).map_err(|e| AppError::Other(format!("provider_config.json 无法解析：{}", e)))?;

        if seeds.is_empty() {
            return Err(AppError::Other("未选择模型".into()));
        }

        let base_url_before = Self::base_url_of(&current).map(str::to_string);
        let key_before = Self::key_of(&current).map(str::to_string);
        let models_before = Self::models_of(&current);

        // 保留量：非托管供应商 + 非托管模型规则（用户自建的东西不会被覆盖）
        let foreign_providers = current
            .pointer("/config/providerConfigRules/providerRules")
            .and_then(|r| r.as_array())
            .map(|arr| arr.iter().filter(|r| r.get("providerId").and_then(|x| x.as_str()) != Some(PROVIDER_ID)).count())
            .unwrap_or(0);
        let foreign_models = current
            .pointer("/config/modelConfigRules/providerModelRules")
            .and_then(|r| r.as_array())
            .map(|arr| arr.iter().filter(|r| r.get("providerId").and_then(|x| x.as_str()) != Some(PROVIDER_ID)).count())
            .unwrap_or(0);

        let diff = vec![
            DiffRow {
                field: "服务地址".into(),
                before: base_url_before.clone().unwrap_or_else(|| "未配置".into()),
                after: Self::endpoint(&input.base_url),
            },
            DiffRow {
                field: "模型条目".into(),
                before: if models_before.is_empty() { "无".into() } else { models_before.join("、") },
                after: seeds.iter().map(|s| s.id.clone()).collect::<Vec<_>>().join("、"),
            },
        ];

        Ok(InstallPlan {
            target: "zcode".into(),
            path: path.display().to_string(),
            added: seeds.iter().map(|s| s.id.clone()).collect(),
            overwritten: if Self::is_managed(&current) { 1 } else { 0 },
            preserved: foreign_providers + foreign_models,
            requires_restart: true,
            warnings: vec![
                "ZCode 需重启（或重新打开设置页）后新的供应商与模型才会出现在模型下拉框".into(),
                "只写入 GreenPool 供应商，你自建的供应商与模型规则不受影响".into(),
            ],
            diff,
            related_lite: None,
            related_reasoning: None,
            base_url_before,
            base_url_after: Self::endpoint(&input.base_url),
            key_before,
            key_after: input.api_key.clone(),
        })
    }

    fn apply(
        &self,
        input: &WriteInput,
        seeds: &[ModelSeed],
        custom_path: Option<&Path>,
    ) -> AppResult<ApplyResult> {
        let path = self.existing_path(custom_path).ok_or(AppError::TargetNotFound)?;

        // ① 只读体检前置：失败不产生任何副作用（不留孤儿备份）
        if seeds.is_empty() {
            return Err(AppError::Other("未选择模型".into()));
        }
        if let Some(parent) = path.parent() {
            if !parent.exists() {
                return Err(AppError::TargetNotFound); // 禁止静默创建目录（§11.1）
            }
        }
        let raw = fs_atomic::read_string(&path)?;
        let mut v: Value =
            serde_json::from_str(&raw).map_err(|e| AppError::Other(format!("provider_config.json 无法解析：{}", e)))?;
        if !v.is_object() {
            return Err(AppError::Other("provider_config.json 顶层必须是对象".into()));
        }

        // ② 体检通过后才留还原点（已是 GP 托管态则不链式备份）
        let managed = Self::is_managed(&v);
        let backup = if managed { None } else { Some(fs_atomic::backup(&path)?) };

        // ③ 写入
        let model_ids: Vec<String> = seeds.iter().map(|s| s.id.clone()).collect();
        upsert_provider(&mut v, input, &model_ids);
        upsert_model_rules(&mut v, &model_ids, seeds);

        let content = serde_json::to_string_pretty(&v)?;
        fs_atomic::atomic_write(&path, &content)?;

        // ④ 回读校验：供应商三要素 + 模型清单逐一相等
        let back = fs_atomic::read_string(&path)?;
        let parsed: Value = serde_json::from_str(&back)?;
        let expect_url = Self::endpoint(&input.base_url);
        let verify_ok = Self::base_url_of(&parsed) == Some(expect_url.as_str())
            && Self::key_of(&parsed) == Some(input.api_key.as_str())
            && Self::models_of(&parsed) == model_ids;

        if !verify_ok {
            return Err(AppError::VerifyFailed(match &backup {
                Some(bak) => match super::ConfigAdapter::rollback(self, bak, &path) {
                    Ok(()) => "回读内容与预期不一致，已自动还原为写入前配置".into(),
                    Err(e) => format!("回读内容与预期不一致，且自动还原失败（备份：{}）：{}", bak.display(), e),
                },
                None => "回读内容与预期不一致（无可用还原点，请重试）".into(),
            }));
        }

        Ok(ApplyResult {
            extra_backups: Vec::new(),
            status: "applied".into(),
            path: path.display().to_string(),
            backup_path: backup.map(|b| b.display().to_string()),
            verify_ok: true,
            requires_restart: true,
            message: "已写入".into(),
        })
    }

    fn is_managed_content(&self, raw: &str) -> bool {
        serde_json::from_str::<Value>(raw)
            .map(|v| Self::is_managed(&v))
            .unwrap_or(false)
    }

    fn rollback(&self, backup: &Path, target: &Path) -> AppResult<()> {
        if !backup.exists() {
            return Err(AppError::RollbackFailed("备份文件不存在".into()));
        }
        let content = fs_atomic::read_string(backup)?;
        let expected = fs_atomic::digest(backup)?;
        fs_atomic::atomic_write(target, &content)?;
        if fs_atomic::verify_digest(target, &expected) {
            Ok(())
        } else {
            Err(AppError::RollbackFailed("还原后校验不一致".into()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seed(id: &str) -> ModelSeed {
        ModelSeed {
            id: id.into(),
            supports_tool_call: true,
            supports_images: true,
            supports_reasoning: true,
        }
    }

    fn input() -> WriteInput {
        WriteInput {
            base_url: "https://aigw.greenpool.cn".into(),
            api_key: "sk-gp".into(),
            model_ids: vec!["deepseek-v4.1-flash".into()],
        }
    }

    /// 用户已有一个自建供应商时，写入后它必须原样保留。
    #[test]
    fn merge_preserves_user_provider() {
        let mut v: Value = serde_json::from_str(
            r#"{
              "schemaVersion": 1,
              "config": {
                "providerOrder": ["new-provider"],
                "providerConfigRules": { "providerRules": [
                  { "providerId": "new-provider", "providerName": "新供应商",
                    "config": { "group": "standard-personal",
                                "access": { "type": "api-key", "apiKey": "sk-user" },
                                "api": { "type": "openai-chat-completions", "baseUrl": "https://api.greenpool.cn/v1" },
                                "personalModelIds": ["deepseek-v4.1-flash"],
                                "modelOrder": ["deepseek-v4.1-flash"] } }
                ] },
                "modelConfigRules": { "providerModelRules": [
                  { "modelId": "deepseek-v4.1-flash", "providerId": "new-provider",
                    "config": { "enabled": true, "properties": { "contextWindow": 123 } } }
                ], "manualProviderModelRules": [] }
              }
            }"#,
        )
        .unwrap();

        let ids = vec!["deepseek-v4.1-flash".to_string(), "glm-5.3".to_string()];
        upsert_provider(&mut v, &input(), &ids);
        upsert_model_rules(&mut v, &ids, &[seed("deepseek-v4.1-flash"), seed("glm-5.3")]);

        // 自建供应商仍在，且未被改写
        let user = v
            .pointer("/config/providerConfigRules/providerRules")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r.get("providerId").and_then(|x| x.as_str()) == Some("new-provider"))
            .expect("用户供应商必须保留");
        assert_eq!(user.pointer("/config/access/apiKey").unwrap(), "sk-user");

        // greenpool 供应商写入正确
        assert!(ZCodeAdapter::is_managed(&v));
        assert_eq!(ZCodeAdapter::base_url_of(&v), Some("https://aigw.greenpool.cn/v1"));
        assert_eq!(ZCodeAdapter::key_of(&v), Some("sk-gp"));
        assert_eq!(ZCodeAdapter::models_of(&v), ids);

        // 模型规则：两个 greenpool + 1 个用户原有
        let rules = v
            .pointer("/config/modelConfigRules/providerModelRules")
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(rules.len(), 3);
        // 既有同 modelId 条目被复用为其能力模板（contextWindow=123）
        let gp_flash = rules
            .iter()
            .find(|r| {
                r.get("providerId").and_then(|x| x.as_str()) == Some("greenpool")
                    && r.get("modelId").and_then(|x| x.as_str()) == Some("deepseek-v4.1-flash")
            })
            .unwrap();
        assert_eq!(gp_flash.pointer("/config/properties/contextWindow").unwrap(), 123);
    }

    /// 再次导入时：未选中的旧 greenpool 模型规则应被摘掉，用户规则不动。
    #[test]
    fn reapply_drops_deselected_greenpool_models_only() {
        let mut v: Value = serde_json::from_str(
            r#"{"config":{"modelConfigRules":{"providerModelRules":[
                 {"modelId":"glm-5.3","providerId":"greenpool","config":{"enabled":true}},
                 {"modelId":"kimi-k3-1","providerId":"greenpool","config":{"enabled":true}},
                 {"modelId":"kimi-k3-1","providerId":"other","config":{"enabled":true}}
               ]}}}"#,
        )
        .unwrap();

        let ids = vec!["glm-5.3".to_string()];
        upsert_model_rules(&mut v, &ids, &[seed("glm-5.3")]);

        let rules = v
            .pointer("/config/modelConfigRules/providerModelRules")
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(rules.len(), 2, "只应摘掉 greenpool 的未选中项：{:?}", rules);
        assert!(rules.iter().any(|r| r.get("providerId").and_then(|x| x.as_str()) == Some("other")));
    }

    /// 空配置（首次接管、没有任何供应商）也要能长成完整结构。
    #[test]
    fn builds_structure_from_empty_config() {
        let mut v = json!({ "schemaVersion": 1 });
        let ids = vec!["deepseek-v4.1-flash".to_string()];
        upsert_provider(&mut v, &input(), &ids);
        upsert_model_rules(&mut v, &ids, &[seed("deepseek-v4.1-flash")]);

        assert!(ZCodeAdapter::is_managed(&v));
        assert_eq!(
            v.pointer("/config/providerOrder").unwrap().as_array().unwrap().len(),
            1
        );
        assert_eq!(ZCodeAdapter::models_of(&v), ids);
    }

    /// endpoint 拼接不应产生双斜杠。
    #[test]
    fn endpoint_normalizes_trailing_slash() {
        assert_eq!(ZCodeAdapter::endpoint("https://aigw.greenpool.cn/"), "https://aigw.greenpool.cn/v1");
        assert_eq!(ZCodeAdapter::endpoint("https://aigw.greenpool.cn"), "https://aigw.greenpool.cn/v1");
    }
}
