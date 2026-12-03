use super::*;
use chain_panel::rental;
use serde::Serialize;

#[derive(Deserialize)]
pub struct CustomerInput {
    id: Option<String>,
    name: String,
    #[serde(default)]
    contact: String,
    #[serde(default)]
    notes: String,
}
pub async fn save_customer(
    State(app): State<App>,
    Json(input): Json<CustomerInput>,
) -> ApiResult<Json<Value>> {
    let name = input.name.trim();
    ensure!(
        !name.is_empty() && name.len() <= 120,
        "客户称呼须为 1–120 字节"
    );
    ensure!(
        input.contact.len() <= 500 && input.notes.len() <= 4000,
        "客户联系方式或备注过长"
    );
    let customer = edit(&app, |doc| {
        ensure!(
            input
                .id
                .as_ref()
                .is_none_or(|id| doc.customers.iter().any(|c| &c.id == id)),
            "客户不存在"
        );
        let customer = Customer {
            id: input.id.unwrap_or_else(id),
            name: name.into(),
            contact: input.contact,
            notes: input.notes,
        };
        doc.customers.retain(|c| c.id != customer.id);
        doc.customers.push(customer.clone());
        Ok(customer)
    })?;
    Ok(Json(json!(customer)))
}
pub async fn delete_customer(
    State(app): State<App>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    edit(&app, |doc| {
        ensure!(doc.customers.iter().any(|c| c.id == id), "客户不存在");
        doc.rentals.retain(|k, _| {
            doc.lines.iter().any(|l| &l.id == k) || doc.customer_plans.iter().any(|p| p.key() == *k)
        });
        ensure!(
            !doc.rentals.values().any(|r| r.customer_id == id)
                && !doc.customer_plans.iter().any(|p| p.customer_id == id),
            "客户仍有关联代理或套餐，请先处理这些代理或套餐"
        );
        ensure!(
            !doc.rental_orders.iter().any(|o| {
                o.confirmed_at == 0
                    && o.cancelled_at == 0
                    && o.items.iter().any(|i| i.customer_id == id)
            }),
            "客户仍有待确认订单，请先取消或处理订单"
        );
        doc.customers.retain(|c| c.id != id);
        Ok(())
    })?;
    Ok(Json(json!({"ok":true})))
}

#[derive(Deserialize)]
pub struct RentalInput {
    customer_id: String,
    prices: Prices,
}
pub async fn save_rental(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(input): Json<RentalInput>,
) -> ApiResult<Json<Value>> {
    let value = edit(&app, |doc| {
        ensure!(
            doc.lines
                .iter()
                .any(|l| l.id == id),
            "代理不存在"
        );
        ensure!(chain_panel::plans::for_line(doc, &id).is_none(), "该线路属于共享套餐，请在客户套餐中管理权益和报价");
        ensure!(
            doc.customers.iter().any(|c| c.id == input.customer_id),
            "请选择已有客户"
        );
        input.prices.validate()?;
        let r = doc.rentals.entry(id.clone()).or_default();
        ensure!(
            r.started_at == 0 || r.customer_id.is_empty() || r.customer_id == input.customer_id,
            "已开通代理不能直接更换客户，请为新客户创建代理"
        );
        r.customer_id = input.customer_id;
        r.prices = input.prices;
        patch_deployed_specs(doc, DeployedPatch::Lease(std::slice::from_ref(&id)))?;
        Ok(results(doc, std::slice::from_ref(&id)))
    })?;
    Ok(Json(value))
}

#[derive(Deserialize)]
pub struct ContactInput {
    renewal_contact: String,
}
pub async fn save_contact(
    State(app): State<App>,
    Json(input): Json<ContactInput>,
) -> ApiResult<Json<Value>> {
    ensure!(input.renewal_contact.len() <= 2000, "续费联系方式过长");
    edit(&app, |doc| {
        doc.renewal_contact = input.renewal_contact.trim().into();
        Ok(())
    })?;
    Ok(Json(json!({"ok":true})))
}

fn is_false(value: &bool) -> bool { !*value }

#[derive(Deserialize, Serialize)]
pub struct RenewalInput {
    line_ids: Vec<String>,
    term: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    custom_days: Option<u32>,
    #[serde(default, skip_serializing_if = "is_false")]
    activate_on_first_use: bool,
    #[serde(default)]
    amounts: BTreeMap<String, u64>,
    #[serde(default)]
    note: String,
    request_id: String,
}
fn selection(doc: &Document, ids: &[String]) -> Result<()> {
    ensure!(!ids.is_empty() && ids.len() <= 500, "请选择 1–500 项代理或套餐");
    ensure!(
        ids.iter().collect::<BTreeSet<_>>().len() == ids.len(),
        "代理选择有重复"
    );
    ensure!(
        ids.iter().all(|id| doc.lines.iter().any(|l| l.id == *id)
            || doc.customer_plans.iter().any(|plan| plan.key() == *id)),
        "所选代理或套餐不存在"
    );
    Ok(())
}

fn billing_target<'a>(doc: &'a Document, id: &str) -> Result<(&'a str, &'a Rental)> {
    ensure!(id.starts_with("plan:") || chain_panel::plans::for_line(doc, id).is_none(),
        "套餐成员线路不能独立收款或续费，请选择所属共享套餐");
    let lease = doc.rentals.get(id).context("请先设置客户归属和续费报价")?;
    if id.starts_with("plan:") {
        let plan = doc.customer_plans.iter().find(|p| p.key() == id).context("共享套餐不存在")?;
        ensure!(plan.customer_id == lease.customer_id, "套餐客户与租赁归属不一致，请先核对");
        Ok((&plan.name, lease))
    } else {
        let line = doc.lines.iter().find(|l| l.id == id).context("代理不存在")?;
        Ok((&line.name, lease))
    }
}

struct ResolvedRenewalItem {
    line_id: String,
    line_name: String,
    customer_id: String,
    customer_name: String,
    quoted_fen: u64,
    amount_fen: u64,
    lease: Rental,
}

fn validate_renewal_request(input: &RenewalInput) -> Result<String> {
    ensure!(
        !input.request_id.is_empty() && input.request_id.len() <= 120,
        "续费请求标识无效"
    );
    ensure!(input.note.len() <= 2000, "续费备注过长");
    Ok(digest(&serde_json::to_string(input)?))
}

fn resolve_renewal(doc: &Document, input: &RenewalInput) -> Result<(u32, Vec<ResolvedRenewalItem>)> {
    selection(doc, &input.line_ids)?;
    ensure!(
        input.amounts.keys().all(|id| input.line_ids.contains(id)),
        "实收金额包含未选中的代理"
    );
    if input.activate_on_first_use {
        ensure!(
            input.line_ids.iter().all(|id| !id.starts_with("plan:")),
            "首次连接激活计期仅支持单条独立代理租赁，不支持共享套餐"
        );
    }
    if input.term == "days" {
        let days = input.custom_days.context("请填写自定义开通天数")?;
        ensure!((1..=3650).contains(&days), "自定义天数须为 1–3650 天");
        ensure!(
            input.line_ids.iter().all(|id| !id.starts_with("plan:")),
            "自定义天数卡仅支持单条独立代理租赁"
        );
    } else {
        ensure!(input.custom_days.is_none(), "标准周期无需填写自定义天数");
    }
    let months = if input.term == "days" { 0 } else { rental::term_months(&input.term)? };
    let mut items = Vec::with_capacity(input.line_ids.len());
    for line_id in &input.line_ids {
        let (name, current) = billing_target(doc, line_id)?;
        ensure!(
            !current.awaiting_first_use(),
            "该线路已有待首连激活的租期权益，请待客户首次连接激活后再续费"
        );
        let customer = doc
            .customers
            .iter()
            .find(|c| c.id == current.customer_id)
            .context("客户不存在")?;
        let quoted_fen = if input.term == "days" {
            input.amounts.get(line_id).copied().unwrap_or(0)
        } else {
            rental::price(&current.prices, &input.term)?
        };
        let amount_fen = input.amounts.get(line_id).copied().unwrap_or(quoted_fen);
        ensure!(amount_fen <= rental::MAX_PRICE, "实收金额超出有效范围");
        items.push(ResolvedRenewalItem {
            line_id: line_id.clone(),
            line_name: name.into(),
            customer_id: customer.id.clone(),
            customer_name: customer.name.clone(),
            quoted_fen,
            amount_fen,
            lease: current.clone(),
        });
    }
    Ok((months, items))
}

fn apply_resolved_renewal(
    doc: &mut Document,
    input: &RenewalInput,
    hash: String,
    months: u32,
    items: Vec<ResolvedRenewalItem>,
    at: u64,
) -> Result<Vec<Payment>> {
    if input.activate_on_first_use {
        for id in &input.line_ids {
            for line in doc.lines.iter().chain(&doc.applied_lines).filter(|l| &l.id == id) {
                let entry = line.hops.first().and_then(|h| doc.nodes.iter().find(|n| n.id == h.node_id)).context("入口节点不存在")?;
                require_entry_agent_first_use(entry)?;
            }
        }
    }
    let mut records = Vec::with_capacity(items.len());
    let mut updates = Vec::with_capacity(items.len());
    for mut item in items {
        let previous = rental::renew_with_options(
            &mut item.lease,
            &input.term,
            input.custom_days,
            input.activate_on_first_use,
            at,
        )?;
        records.push(Payment {
            id: id(),
            request_id: input.request_id.clone(),
            request_hash: hash.clone(),
            line_id: item.line_id.clone(),
            customer_id: item.customer_id,
            line_name: item.line_name,
            customer_name: item.customer_name,
            term: if input.term == "days" {
                format!("days:{}", input.custom_days.unwrap_or(0))
            } else {
                input.term.clone()
            },
            months,
            amount_fen: item.amount_fen,
            created: at,
            previous_expires_at: previous,
            expires_at: item.lease.expires_at,
            note: input.note.clone(),
        });
        updates.push((item.line_id, item.lease));
    }
    for (id, lease) in updates {
        doc.rentals.insert(id, lease);
    }
    doc.payments.extend(records.clone());
    patch_deployed_specs(doc, DeployedPatch::Lease(&input.line_ids))?;
    Ok(records)
}

fn renew_selected(doc: &mut Document, input: &RenewalInput, at: u64) -> Result<Vec<Payment>> {
    let hash = validate_renewal_request(input)?;
    let old: Vec<_> = doc
        .payments
        .iter()
        .filter(|p| p.request_id == input.request_id)
        .cloned()
        .collect();
    if !old.is_empty() {
        ensure!(
            old.iter().all(|p| p.request_hash == hash),
            "该续费请求标识已用于另一笔操作"
        );
        return Ok(old);
    }
    let (months, items) = resolve_renewal(doc, input)?;
    apply_resolved_renewal(doc, input, hash, months, items, at)
}
pub async fn renew(
    State(app): State<App>,
    axum::Extension(actor): axum::Extension<chain_panel::security::Actor>,
    Json(input): Json<RenewalInput>,
) -> ApiResult<Json<Value>> {
    let value = edit(&app, |doc| {
        let payments = renew_ordered(doc, &input, now(), Some(&actor))?;
        let mut value = results(doc, &input.line_ids);
        value["payments"] = json!(payments);
        Ok(value)
    })?;
    Ok(Json(value))
}

fn pending_order(doc: &mut Document, input: &RenewalInput, at: u64, actor: Option<&chain_panel::security::Actor>) -> Result<RentalOrder> {
    let hash = validate_renewal_request(input)?;
    if let Some(order) = doc.rental_orders.iter().find(|o| o.request_id == input.request_id) {
        ensure!(order.request_hash == hash, "该请求已用于另一张订单，请核对原订单");
        return Ok(order.clone());
    }
    ensure!(!doc.payments.iter().any(|p| p.request_id == input.request_id), "该请求已有历史收款，请核对收款记录");
    let (_, resolved) = resolve_renewal(doc, input)?;
    let items = resolved
        .into_iter()
        .map(|item| RentalOrderItem {
            line_id: item.line_id,
            customer_id: item.customer_id,
            line_name: item.line_name,
            customer_name: item.customer_name,
            quoted_fen: item.quoted_fen,
            amount_fen: item.amount_fen,
            started_at: item.lease.started_at,
            expires_at: item.lease.expires_at,
            activation_nonce: item.lease.activation_nonce,
        })
        .collect();
    let order = RentalOrder {
        id: id(),
        request_id: input.request_id.clone(),
        request_hash: hash,
        created: at,
        confirmed_at: 0,
        cancelled_at: 0,
        term: input.term.clone(),
        custom_days: input.custom_days,
        activate_on_first_use: input.activate_on_first_use,
        amounts: input.amounts.clone(),
        note: input.note.clone(),
        items,
        created_by: actor.cloned(),
        confirmed_by: None,
        cancelled_by: None,
    };
    doc.rental_orders.push(order.clone());
    Ok(order)
}

fn renew_ordered(doc: &mut Document, input: &RenewalInput, at: u64, actor: Option<&chain_panel::security::Actor>) -> Result<Vec<Payment>> {
    // Historical receipts keep their original identity; a retry must not invent an old order.
    if doc.payments.iter().any(|p| p.request_id == input.request_id) {
        return renew_selected(doc, input, at);
    }
    let hash = validate_renewal_request(input)?;
    let (months, resolved) = resolve_renewal(doc, input)?;
    let order_id = if let Some(existing) = doc.rental_orders.iter().find(|o| o.request_id == input.request_id) {
        ensure!(existing.request_hash == hash, "该请求已用于另一张订单，请核对原订单");
        ensure!(existing.cancelled_at == 0, "订单已取消，不能确认收款");
        for (item, current) in existing.items.iter().zip(resolved.iter()) {
            ensure!(current.lease.customer_id == item.customer_id, "订单客户归属已变化，请取消订单后重新核对");
            ensure!(current.quoted_fen == item.quoted_fen, "订单报价已变化，请取消订单后重新核对");
            ensure!(
                current.lease.started_at == item.started_at
                    && current.lease.expires_at == item.expires_at
                    && current.lease.activation_nonce == item.activation_nonce,
                "订单权益已变化，请先核对是否已收款或续费，再取消重建"
            );
        }
        existing.id.clone()
    } else {
        let items = resolved
            .iter()
            .map(|item| RentalOrderItem {
                line_id: item.line_id.clone(),
                customer_id: item.customer_id.clone(),
                line_name: item.line_name.clone(),
                customer_name: item.customer_name.clone(),
                quoted_fen: item.quoted_fen,
                amount_fen: item.amount_fen,
                started_at: item.lease.started_at,
                expires_at: item.lease.expires_at,
                activation_nonce: item.lease.activation_nonce,
            })
            .collect();
        let id = id();
        doc.rental_orders.push(RentalOrder {
            id: id.clone(),
            request_id: input.request_id.clone(),
            request_hash: hash.clone(),
            created: at,
            confirmed_at: 0,
            cancelled_at: 0,
            term: input.term.clone(),
            custom_days: input.custom_days,
            activate_on_first_use: input.activate_on_first_use,
            amounts: input.amounts.clone(),
            note: input.note.clone(),
            items,
            created_by: actor.cloned(),
            confirmed_by: None,
            cancelled_by: None,
        });
        id
    };
    let payments = apply_resolved_renewal(doc, input, hash, months, resolved, at)?;
    let saved = doc.rental_orders.iter_mut().find(|o| o.id == order_id).unwrap();
    saved.confirmed_at = at;
    saved.confirmed_by = actor.cloned();
    Ok(payments)
}

pub async fn create_order(State(app): State<App>, axum::Extension(actor): axum::Extension<chain_panel::security::Actor>, Json(input): Json<RenewalInput>) -> ApiResult<Json<Value>> {
    Ok(Json(json!(edit(&app, |doc| pending_order(doc, &input, now(), Some(&actor)))?)))
}

pub async fn order_by_request(State(app): State<App>, Path(request_id): Path<String>) -> ApiResult<Json<Value>> {
    let store = app.store.lock().unwrap();
    let order = store.doc.rental_orders.iter().find(|o| o.request_id == request_id)
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "尚未找到该请求的订单，请核对订单列表"))?;
    Ok(Json(json!(order)))
}

pub async fn confirm_order(State(app): State<App>, Path(id): Path<String>, axum::Extension(actor): axum::Extension<chain_panel::security::Actor>) -> ApiResult<Json<Value>> {
    let value = edit(&app, |doc| {
        let order = doc.rental_orders.iter().find(|o| o.id == id).context("订单不存在")?.clone();
        let input = RenewalInput { line_ids: order.items.iter().map(|i| i.line_id.clone()).collect(),
            term: order.term, custom_days: order.custom_days, activate_on_first_use: order.activate_on_first_use,
            amounts: order.amounts, note: order.note, request_id: order.request_id };
        let payments = renew_ordered(doc, &input, now(), Some(&actor))?;
        Ok(json!({"ok":true,"payments":payments}))
    })?;
    Ok(Json(value))
}

pub async fn cancel_order(State(app): State<App>, Path(id): Path<String>, axum::Extension(actor): axum::Extension<chain_panel::security::Actor>) -> ApiResult<Json<Value>> {
    edit(&app, |doc| {
        let order = doc.rental_orders.iter_mut().find(|o| o.id == id).context("订单不存在")?;
        ensure!(order.confirmed_at == 0, "已收款订单不能取消，请登记退款或金额纠错");
        if order.cancelled_at == 0 { order.cancelled_at = now(); order.cancelled_by = Some(actor.clone()); }
        Ok(())
    })?;
    Ok(Json(json!({"ok":true})))
}

#[derive(Deserialize, Serialize)]
pub struct AdjustmentInput {
    payment_id: String,
    kind: String,
    amount_fen: u64,
    expected_net_fen: u64,
    note: String,
    #[serde(default)]
    disable_line: bool,
    #[serde(default)]
    expected_line_ids: Option<Vec<String>>,
    request_id: String,
}

fn adjust_payment(doc: &mut Document, input: &AdjustmentInput, at: u64, actor: Option<&chain_panel::security::Actor>) -> Result<PaymentAdjustment> {
    ensure!(!input.request_id.is_empty() && input.request_id.len() <= 120, "调整请求标识无效");
    ensure!(!input.note.trim().is_empty() && input.note.len() <= 2000, "请填写不超过 2000 字节的原因或凭据");
    let hash = digest(&serde_json::to_string(input)?);
    if let Some(old) = doc.payment_adjustments.iter().find(|a| a.request_id == input.request_id) {
        ensure!(old.request_hash == hash, "该请求已登记另一笔调整，请核对记录");
        return Ok(old.clone());
    }
    let payment = doc.payments.iter().find(|p| p.id == input.payment_id).context("收款记录不存在")?.clone();
    let mut gross = i64::try_from(payment.amount_fen)?;
    let mut net = gross;
    for adjustment in doc.payment_adjustments.iter().filter(|a| a.payment_id == payment.id) {
        net = net.checked_add(adjustment.delta_fen).context("累计金额溢出")?;
        if adjustment.kind == "correction" { gross = gross.checked_add(adjustment.delta_fen).context("累计金额溢出")?; }
    }
    ensure!(net >= 0 && net as u64 == input.expected_net_fen, "可退金额已变化，请刷新并核对最新记录");
    ensure!(input.amount_fen <= rental::MAX_PRICE, "调整金额超出有效范围");
    let amount = i64::try_from(input.amount_fen)?;
    let delta = match input.kind.as_str() {
        "refund" => {
            ensure!(amount > 0 && amount <= net, "退款须大于零且不能超过可退金额");
            -amount
        }
        "correction" => {
            ensure!(!input.disable_line, "金额纠错不调整代理权益");
            let delta = amount.checked_sub(gross).context("纠错金额溢出")?;
            ensure!(delta != 0, "正确实收金额与当前记录相同");
            ensure!(net.checked_add(delta).is_some_and(|v| v >= 0), "正确实收不能低于已退款总额");
            delta
        }
        _ => anyhow::bail!("请选择人工退款或金额纠错"),
    };
    let affected_line_ids = if input.disable_line {
        target_lines(doc, std::slice::from_ref(&payment.line_id))?.into_iter().collect()
    } else { vec![] };
    if input.disable_line {
        if payment.line_id.starts_with("plan:") || input.expected_line_ids.is_some() {
            let expected: BTreeSet<_> = input.expected_line_ids.as_ref().context("请明确确认套餐全部成员的停用范围")?.iter().cloned().collect();
            ensure!(expected == affected_line_ids.iter().cloned().collect(), "停用范围已变化，请重新核对套餐成员和线路");
        }
        for line in doc.lines.iter_mut().filter(|l| affected_line_ids.contains(&l.id)) { line.enabled = false; }
        patch_deployed_specs(doc, DeployedPatch::Enabled(&affected_line_ids, false))?;
    }
    let adjustment = PaymentAdjustment { id: id(), payment_id: payment.id, request_id: input.request_id.clone(),
        request_hash: hash, kind: input.kind.clone(), delta_fen: delta, created: at, note: input.note.trim().into(),
        disable_line: input.disable_line, affected_line_ids, operator: actor.cloned() };
    doc.payment_adjustments.push(adjustment.clone());
    Ok(adjustment)
}

pub async fn adjust(State(app): State<App>, axum::Extension(actor): axum::Extension<chain_panel::security::Actor>, Json(input): Json<AdjustmentInput>) -> ApiResult<Json<Value>> {
    Ok(Json(json!(edit(&app, |doc| adjust_payment(doc, &input, now(), Some(&actor)))?)))
}

pub async fn adjustment_by_request(State(app): State<App>, Path(request_id): Path<String>) -> ApiResult<Json<Value>> {
    let store = app.store.lock().unwrap();
    let adjustment = store.doc.payment_adjustments.iter().find(|a| a.request_id == request_id)
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "尚未找到该请求的调整，请核对流水后再操作"))?;
    Ok(Json(json!(adjustment)))
}

fn results(doc: &Document, ids: &[String]) -> Value {
    let at = now();
    json!({"ok":true,"results":ids.iter().map(|id| {
        let status = if let Some(plan) = doc.customer_plans.iter().find(|p| p.key() == *id) {
            let states: Vec<_> = plan.lines().map(|line| doc.lines.iter().find(|l| l.id == *line)
                .map(|l| rental::sync_status(doc, l, at)).unwrap_or("pending")).collect();
            if states.contains(&"error") { "error" } else if states.contains(&"unpublished") { "unpublished" }
            else if states.is_empty() || states.contains(&"pending") { "pending" } else { "synced" }
        } else { doc.lines.iter().find(|l| l.id == *id).map(|l| rental::sync_status(doc, l, at)).unwrap_or("pending") };
        json!({"id":id,"sync_status":status})
    }).collect::<Vec<_>>()})
}


#[derive(Deserialize)]
pub struct OperationInput {
    line_ids: Vec<String>,
    action: String,
    limits: Option<LimitsInput>,
}
fn remove_selected(doc: &mut Document, ids: &[String]) -> Result<()> {
    selection(doc, ids)?;
    ensure!(ids.iter().all(|id| !id.starts_with("plan:")), "请通过客户套餐入口删除套餐");
    for id in ids {
        if chain_panel::plans::for_line(doc, id).is_some() {
            let enabled = doc.lines.iter().find(|l| l.id == *id).is_some_and(|l| l.enabled);
            ensure!(!enabled, "启用中的套餐成员线路不能直接删除；请先停用该线路或从套餐移出");
        }
    }
    ensure!(
        !doc.lines
            .iter()
            .chain(doc.applied_lines.iter())
            .any(|line| !ids.contains(&line.id)
                && line.proxy_chain().iter().any(|key| key
                    .strip_prefix("line:")
                    .is_some_and(|id| ids.iter().any(|selected| selected == id)))),
        "所选代理仍被其他链式代理引用，请先移除引用并应用"
    );
    let mut updated_plans = doc.customer_plans.clone();
    let mut updated_rentals = doc.rentals.clone();
    let mut removed_plan_prefixes = Vec::new();
    for plan in &mut updated_plans {
        let plan_id = plan.id.clone();
        for member in &mut plan.members {
            let was_present = member.line_ids.iter().any(|id| ids.contains(id));
            member.line_ids.retain(|id| !ids.contains(id));
            if was_present && member.line_ids.is_empty() {
                removed_plan_prefixes.push(format!("member:{plan_id}:{}", member.id));
            }
        }
        plan.members.retain(|m| !m.line_ids.is_empty());
        if plan.members.is_empty() {
            let key = plan.key();
            ensure!(
                !doc.rental_orders.iter().any(|o| {
                    o.confirmed_at == 0
                        && o.cancelled_at == 0
                        && o.items.iter().any(|i| i.line_id == key)
                }),
                "套餐仍有待确认订单，请先取消订单后再删除最后一条线路"
            );
            updated_rentals.remove(&key);
            removed_plan_prefixes.push(key);
        }
    }
    updated_plans.retain(|p| !p.members.is_empty());
    for id in ids {
        updated_rentals.remove(id);
    }
    let mut active = doc.applied_view();
    active.lines.retain(|line| !ids.contains(&line.id));
    active.rentals = updated_rentals.clone();
    active.customer_plans = updated_plans.clone();
    let configs = compile(&active)?;
    for node in &mut doc.nodes {
        if let Some(config) = configs.get(&node.id) {
            if node
                .desired
                .as_ref()
                .is_some_and(|old| old.config != *config)
            {
                node.desired = Some(Desired {
                    revision: format!("remove-{}", id()),
                    config: config.clone(),
                });
            }
        }
    }
    doc.customer_plans = updated_plans;
    doc.rentals = updated_rentals;
    for key in removed_plan_prefixes {
        doc.customer_query_tokens.remove(&key);
    }
    doc.lines.retain(|l| !ids.contains(&l.id));
    doc.applied_lines.retain(|l| !ids.contains(&l.id));
    for id in ids {
        doc.checks.remove(id);
    }
    for s in &mut doc.subscriptions {
        s.line_ids.retain(|id| !ids.contains(id));
    }
    Ok(())
}

fn unlimited(doc: &mut Document, ids: &[String], at: u64) -> Result<()> {
    ensure!(ids.iter().all(|id| !id.starts_with("plan:") && chain_panel::plans::for_line(doc, id).is_none()),
        "套餐成员线路不能单独取消到期限制，请在共享套餐中管理权益");
    for id in ids {
        let lease = doc.rentals.entry(id.clone()).or_default();
        if lease.started_at == 0 {
            lease.started_at = at;
        }
        lease.expires_at = 0;
        lease.paid_months = 0;
        lease.pending_days = 0;
        lease.pending_months = 0;
    }
    patch_deployed_specs(doc, DeployedPatch::Lease(ids))
}
pub async fn operate_route(
    state: State<App>,
    scopes: Option<Extension<chain_panel::security::AutomationScopes>>,
    Json(input): Json<OperationInput>,
) -> ApiResult<Json<Value>> {
    if let Some(Extension(scopes)) = scopes
        && input.action == "unlimited"
        && !scopes.0.contains(&AutomationScope::RentalsWrite)
    {
        return Err(error(StatusCode::FORBIDDEN, "设为无限期需要 rentals:write 作用域"));
    }
    operate(state, Json(input)).await
}

pub async fn operate(
    State(app): State<App>,
    Json(input): Json<OperationInput>,
) -> ApiResult<Json<Value>> {
    let value = edit(&app, |doc| {
        selection(doc, &input.line_ids)?;
        ensure!(input.line_ids.iter().all(|id| !id.starts_with("plan:")), "此操作只接受代理线路，请使用套餐管理入口");
        match input.action.as_str() {
            "enable" | "disable" => {
                for line in doc
                    .lines
                    .iter_mut()
                    .filter(|l| input.line_ids.contains(&l.id))
                {
                    line.enabled = input.action == "enable";
                }
                patch_deployed_specs(doc, DeployedPatch::Enabled(&input.line_ids, input.action == "enable"))?;
            }
            "limits" | "reset_quota" => {
                let targets = doc.lines.iter_mut().filter(|l| input.line_ids.contains(&l.id));
                let patch = if input.action == "limits" {
                    let limits = input.limits.as_ref().context("请填写额度和限速")?;
                    for line in targets {
                        line.limits = limits.apply_to(&line.limits);
                        chain_panel::access::validate_line(line)?;
                    }
                    DeployedPatch::Limits(&input.line_ids, limits)
                } else {
                    let at = now();
                    for line in targets {
                        line.limits.quota_reset_at = at.max(line.limits.quota_reset_at.saturating_add(1));
                    }
                    DeployedPatch::ResetQuota(&input.line_ids)
                };
                patch_deployed_specs(doc, patch)?;
                for line in doc.lines.iter().chain(&doc.applied_lines).filter(|l| input.line_ids.contains(&l.id)) {
                    if line.limits.quota_cycle == QuotaCycle::OneTime || line.limits.quota_reset_at > 0 {
                        let entry = line.hops.first().and_then(|h| doc.nodes.iter().find(|n| n.id == h.node_id)).context("入口节点不存在")?;
                        require_entry_agent(entry, false, false, false, true)?;
                    }
                }
            }
            "delete" => remove_selected(doc, &input.line_ids)?,
            "unlimited" => unlimited(doc, &input.line_ids, now())?,
            _ => anyhow::bail!("不支持的批量操作"),
        }
        Ok(results(doc, &input.line_ids))
    })?;
    Ok(Json(value))
}

pub async fn delete_one(State(app): State<App>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    edit(&app, |doc| remove_selected(doc, &[id]))?;
    Ok(Json(json!({"ok":true})))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> Document {
        let mut doc = Document::default();
        doc.customers.push(Customer {
            id: "customer".into(),
            name: "客户".into(),
            contact: "private".into(),
            notes: "internal".into(),
        });
        doc.lines.push(
            serde_json::from_value(json!({"id":"a","name":"代理 A","kind":"vless","hops":[]}))
                .unwrap(),
        );
        doc.rentals.insert(
            "a".into(),
            Rental {
                customer_id: "customer".into(),
                prices: Prices {
                    monthly: Some(2000),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        doc
    }
    fn input() -> RenewalInput {
        RenewalInput {
            line_ids: vec!["a".into()],
            term: "monthly".into(),
            custom_days: None,
            activate_on_first_use: false,
            amounts: BTreeMap::new(),
            note: "线下收款".into(),
            request_id: "request".into(),
        }
    }
    #[test]
    fn renewal_retries_do_not_duplicate_money_or_time() {
        let mut doc = fixture();
        let p = renew_selected(&mut doc, &input(), 1_800_000_000).unwrap();
        let expires = doc.rentals["a"].expires_at;
        let again = renew_selected(&mut doc, &input(), 1_800_000_100).unwrap();
        assert_eq!(p[0].id, again[0].id);
        assert_eq!(doc.payments.len(), 1);
        assert_eq!(doc.rentals["a"].expires_at, expires);
        let mut wrong = input();
        wrong.note = "another".into();
        assert!(renew_selected(&mut doc, &wrong, 1_800_000_100).is_err());
    }
    #[test]
    fn invalid_batch_cannot_partly_renew() {
        let mut doc = fixture();
        let mut second = doc.lines[0].clone();
        second.id = "b".into();
        doc.lines.push(second);
        let mut input = input();
        input.line_ids.push("b".into());
        assert!(renew_selected(&mut doc, &input, 1_800_000_000).is_err());
        assert_eq!(doc.rentals["a"].started_at, 0);
        assert!(doc.payments.is_empty());
    }
    #[test]
    fn disabled_price_and_invalid_amount_are_rejected() {
        let mut doc = fixture();
        let mut value = input();
        value.term = "yearly".into();
        assert!(renew_selected(&mut doc, &value, 1_800_000_000).is_err());
        value.term = "monthly".into();
        value.amounts.insert("a".into(), rental::MAX_PRICE + 1);
        assert!(renew_selected(&mut doc, &value, 1_800_000_000).is_err());
        assert!(doc.payments.is_empty());
    }

    #[test]
    fn unlimited_keeps_quotas_and_disabled_state_without_payment() {
        let mut doc = fixture();
        doc.rentals.clear();
        doc.lines[0].enabled = false;
        doc.lines[0].limits.monthly_gib = Some(10.0);
        unlimited(&mut doc, &["a".into()], 1_800_000_000).unwrap();
        let lease = &doc.rentals["a"];
        assert_eq!((lease.started_at, lease.expires_at), (1_800_000_000, 0));
        assert!(!doc.lines[0].enabled);
        assert_eq!(doc.lines[0].limits.monthly_gib, Some(10.0));
        assert!(doc.payments.is_empty());
    }

    #[test]
    fn pending_order_does_not_grant_service_and_confirmation_is_idempotent() {
        let mut doc = fixture();
        let actor = chain_panel::security::Actor { id: "operator".into(), name: "财务".into(), role: chain_panel::security::Role::Finance };
        let order = pending_order(&mut doc, &input(), 1_800_000_000, Some(&actor)).unwrap();
        let again = pending_order(&mut doc, &input(), 1_800_000_001, Some(&actor)).unwrap();
        assert_eq!(order.id, again.id);
        assert_eq!(doc.rental_orders.len(), 1);
        assert_eq!(doc.rentals["a"].started_at, 0);
        assert!(doc.payments.is_empty());
        let paid = renew_ordered(&mut doc, &input(), 1_800_000_100, Some(&actor)).unwrap();
        let lease = serde_json::to_value(&doc.rentals["a"]).unwrap();
        let retried = renew_ordered(&mut doc, &input(), 1_800_000_200, None).unwrap();
        assert_eq!(paid[0].id, retried[0].id);
        assert_eq!(doc.payments.len(), 1);
        assert_eq!(serde_json::to_value(&doc.rentals["a"]).unwrap(), lease);
        assert_eq!(doc.rental_orders[0].confirmed_at, 1_800_000_100);
        assert_eq!(doc.rental_orders[0].confirmed_by.as_ref().unwrap().id, actor.id);
        assert_eq!(doc.rental_orders[0].created_by.as_ref().unwrap().name, actor.name);
    }

    #[test]
    fn pending_order_rejects_customer_price_and_entitlement_changes() {
        for change in ["customer", "price", "term", "cancel"] {
            let mut doc = fixture();
            pending_order(&mut doc, &input(), 1_800_000_000, None).unwrap();
            match change {
                "customer" => doc.rentals.get_mut("a").unwrap().customer_id = "another".into(),
                "price" => doc.rentals.get_mut("a").unwrap().prices.monthly = Some(3000),
                "term" => doc.rentals.get_mut("a").unwrap().expires_at = 1_900_000_000,
                _ => doc.rental_orders[0].cancelled_at = 1_800_000_001,
            }
            let before = serde_json::to_value(&doc.rentals).unwrap();
            assert!(renew_ordered(&mut doc, &input(), 1_800_000_100, None).is_err(), "{change}");
            assert!(doc.payments.is_empty());
            assert_eq!(serde_json::to_value(&doc.rentals).unwrap(), before);
        }
    }

    #[test]
    fn legacy_data_keeps_receipts_credentials_and_rental_terms_without_invented_orders() {
        let mut doc = fixture();
        doc.rentals.get_mut("a").unwrap().query_token_hash = "original-query-hash".into();
        renew_selected(&mut doc, &input(), 1_800_000_000).unwrap();
        doc.lines[0].enabled = false;
        doc.lines[0].limits = Limits { monthly_gib: Some(100.0), upload_mbps: Some(20.0), download_mbps: Some(80.0), ..Default::default() };
        doc.lines[0].access.password = "original-proxy-password".into();
        doc.lines[0].hops = serde_json::from_value(json!([{"node_id":"node","port":24443,"uuid":"00000000-0000-4000-8000-000000000001"}])).unwrap();
        let mut node: Node = serde_json::from_value(json!({"id":"node","name":"原节点","host":"proxy.example",
            "token_hash":"original-agent-hash","reality":{"target":"origin.example:443","server_name":"origin.example",
                "private_key":"original-private","public_key":"original-public","short_id":"abcd"}})).unwrap();
        node.report.traffic.insert("a".into(), Traffic { upload: 111, download: 222, charged: Some(777),
            cycle_start: doc.rentals["a"].started_at, epoch: "original-epoch".into(), blocked: true, ..Default::default() });
        doc.nodes.push(node.clone());
        doc.applied_nodes.push(node);
        doc.applied_lines = doc.lines.clone();
        doc.subscriptions.push(Subscription { id: "original-subscription".into(), name: "旧订阅".into(),
            token_hash: "original-subscription-hash".into(), line_ids: vec!["a".into()], created: 1_800_000_000,
            ..Default::default() });
        let before = serde_json::to_value(&doc).unwrap();
        let mut legacy = before.clone();
        legacy.as_object_mut().unwrap().remove("rental_orders");
        legacy.as_object_mut().unwrap().remove("payment_adjustments");
        legacy.as_object_mut().unwrap().remove("customer_plans");
        legacy.as_object_mut().unwrap().remove("customer_ledgers");
        legacy.as_object_mut().unwrap().remove("customer_query_tokens");
        legacy.as_object_mut().unwrap().remove("operator_members");
        legacy.as_object_mut().unwrap().remove("operator_audit");
        let mut loaded: Document = serde_json::from_value(legacy).unwrap();
        assert!(loaded.rental_orders.is_empty());
        assert!(loaded.payment_adjustments.is_empty());
        assert!(loaded.customer_plans.is_empty());
        assert!(loaded.customer_ledgers.is_empty());
        assert!(loaded.customer_query_tokens.is_empty());
        assert!(loaded.operator_members.is_empty());
        assert!(loaded.operator_audit.is_empty());
        renew_ordered(&mut loaded, &input(), 1_800_000_100, None).unwrap();
        assert!(loaded.rental_orders.is_empty());
        let after = serde_json::to_value(&loaded).unwrap();
        for key in ["payments", "rentals", "lines", "applied_lines", "nodes", "applied_nodes", "subscriptions", "customers"] {
            assert_eq!(before[key], after[key], "{key}");
        }
        assert_eq!(loaded.nodes[0].report.traffic["a"].charged, Some(777));
        assert!(!loaded.lines[0].enabled);
        assert_eq!(before, after);
    }

    fn refund(payment: &Payment) -> AdjustmentInput {
        AdjustmentInput { payment_id: payment.id.clone(), kind: "refund".into(), amount_fen: 500,
            expected_net_fen: payment.amount_fen, note: "线下退款凭据".into(), disable_line: false, expected_line_ids: None, request_id: "refund-1".into() }
    }

    #[test]
    fn refunds_are_idempotent_bounded_and_preserve_original_receipts_and_rights() {
        let mut doc = fixture();
        let payment = renew_ordered(&mut doc, &input(), 1_800_000_000, None).unwrap().remove(0);
        let before = serde_json::to_value(&doc.rentals).unwrap();
        let request = refund(&payment);
        let first = adjust_payment(&mut doc, &request, 1_800_000_100, None).unwrap();
        let retry = adjust_payment(&mut doc, &request, 1_800_000_200, None).unwrap();
        assert_eq!(first.id, retry.id);
        assert_eq!(doc.payment_adjustments.len(), 1);
        assert_eq!(doc.payments[0].amount_fen, 2000);
        assert_eq!(serde_json::to_value(&doc.rentals).unwrap(), before);
        let mut excess = refund(&payment);
        excess.request_id = "refund-2".into();
        excess.expected_net_fen = 1500;
        excess.amount_fen = 1501;
        assert!(adjust_payment(&mut doc, &excess, 1_800_000_300, None).is_err());
        excess.amount_fen = 1500;
        excess.expected_net_fen = 2000;
        assert!(adjust_payment(&mut doc, &excess, 1_800_000_300, None).is_err());
        assert_eq!(doc.payment_adjustments.len(), 1);
    }

    #[test]
    fn corrections_are_not_new_receipts_and_cannot_erase_refunded_money() {
        let mut doc = fixture();
        let payment = renew_ordered(&mut doc, &input(), 1_800_000_000, None).unwrap().remove(0);
        let before = serde_json::to_value(&doc.rentals).unwrap();
        adjust_payment(&mut doc, &refund(&payment), 1_800_000_100, None).unwrap();
        let mut correction = AdjustmentInput { payment_id: payment.id, kind: "correction".into(), amount_fen: 3000,
            expected_net_fen: 1500, note: "实际到账30元，原录入20元".into(), disable_line: false, expected_line_ids: None, request_id: "correction-1".into() };
        let record = adjust_payment(&mut doc, &correction, 1_800_000_200, None).unwrap();
        assert_eq!(record.delta_fen, 1000);
        assert_eq!(doc.payments.len(), 1);
        assert_eq!(doc.payments[0].amount_fen, 2000);
        assert_eq!(serde_json::to_value(&doc.rentals).unwrap(), before);
        correction.request_id = "correction-2".into();
        correction.expected_net_fen = 2500;
        correction.amount_fen = 499;
        assert!(adjust_payment(&mut doc, &correction, 1_800_000_300, None).is_err());
        assert_eq!(doc.payment_adjustments.len(), 2);
    }

    #[test]
    fn refund_disable_requires_explicit_choice_without_rewriting_lease_or_quota() {
        let mut doc = fixture();
        doc.lines[0].enabled = true;
        doc.lines[0].limits.monthly_gib = Some(100.0);
        let payment = renew_ordered(&mut doc, &input(), 1_800_000_000, None).unwrap().remove(0);
        let before = serde_json::to_value(&doc.rentals).unwrap();
        let mut request = refund(&payment);
        request.disable_line = true;
        let admin = Actor { id: "admin".into(), name: "管理员".into(), role: Role::Admin };
        adjust_payment(&mut doc, &request, 1_800_000_100, Some(&admin)).unwrap();
        assert!(!doc.lines[0].enabled);
        assert_eq!(doc.lines[0].limits.monthly_gib, Some(100.0));
        assert_eq!(serde_json::to_value(&doc.rentals).unwrap(), before);
        assert!(doc.payment_adjustments[0].disable_line);
    }

    fn plan_fixture() -> (Document, RenewalInput) {
        let mut doc = fixture();
        let mut second = doc.lines[0].clone();
        second.id = "b".into();
        doc.lines.push(second);
        for (i, line) in doc.lines.iter_mut().enumerate() {
            line.enabled = i == 0;
            let node_id = format!("node-{i}");
            line.hops = serde_json::from_value(json!([{"node_id":node_id,"port":24443,"uuid":format!("00000000-0000-4000-8000-00000000000{}", i + 1)}])).unwrap();
            let node: Node = serde_json::from_value(json!({"id":node_id,"name":"入口","host":"proxy.example","token_hash":"test",
                "reality":{"target":"origin.example:443","server_name":"origin.example","private_key":"private","public_key":"public","short_id":"abcd"},
                "desired":{"revision":"before","config":{"_chain":[{"id":line.id,"lease":null,"resource_ids":[],"unchanged":"original-path"}]}}})).unwrap();
            doc.nodes.push(node);
        }
        doc.applied_lines = doc.lines.clone();
        doc.applied_nodes = doc.nodes.clone();
        let plan: chain_panel::plans::Plan = serde_json::from_value(json!({"id":id(),"name":"共享团队套餐","customer_id":"customer","monthly_gib":100,
            "members":[{"id":id(),"name":"成员","line_ids":["a","b"],"monthly_gib":null}]})).unwrap();
        let key = plan.key();
        let lease = doc.rentals.remove("a").unwrap();
        doc.rentals.insert(key.clone(), lease);
        doc.customer_ledgers.insert(key.clone(), serde_json::from_value(json!({"cycle":1_800_000_000,"end":1_900_000_000,
            "allocations":{"node-0":{"granted":1000,"used":500,"rate":0,"expires":1_900_000_000}},"alerted":0})).unwrap());
        doc.customer_plans.push(plan);
        let mut request = input();
        request.line_ids = vec![key];
        (doc, request)
    }

    #[test]
    fn finance_order_patches_deployed_lease_without_publishing_draft_controls() {
        let (mut doc, request) = plan_fixture();
        let finance = Actor { id: "finance".into(), name: "财务".into(), role: Role::Finance };
        let published = doc.applied_lines[0].clone();
        let spec = &mut doc.nodes[0].desired.as_mut().unwrap().config["_chain"][0];
        spec["enabled"] = json!(published.enabled);
        spec["limits"] = json!(published.limits);
        spec["access_policy"] = json!({"original":true});
        doc.lines[0].enabled = !published.enabled;
        doc.lines[0].limits.upload_mbps = Some(8.0);
        doc.lines[0].chain = vec!["external:draft".into()];
        let at = 1_800_000_000;
        pending_order(&mut doc, &request, at, Some(&finance)).unwrap();
        let payments = renew_ordered(&mut doc, &request, at, Some(&finance)).unwrap();
        assert_eq!(payments.len(), 1);
        assert_eq!(doc.applied_lines[0], published);
        let spec = &doc.nodes[0].desired.as_ref().unwrap().config["_chain"][0];
        assert_eq!(spec["lease"], json!(doc.rentals[&request.line_ids[0]].policy()));
        assert_eq!(spec["resource_ids"][0], request.line_ids[0]);
        assert_eq!(spec["limits"], json!(published.limits));
        assert_eq!(spec["enabled"], published.enabled);
        assert_eq!(spec["access_policy"], json!({"original":true}));
        let targets = [published.id.clone()];
        let limits = doc.lines[0].limits.clone();
        let update = serde_json::from_value(json!(limits)).unwrap();
        patch_deployed_specs(&mut doc, DeployedPatch::Limits(&targets, &update)).unwrap();
        assert_eq!(doc.applied_lines[0].limits, limits);
        assert_eq!(doc.applied_lines[0].enabled, published.enabled);
        doc.lines[0].limits.download_mbps = Some(16.0);
        patch_deployed_specs(&mut doc, DeployedPatch::Enabled(&targets, false)).unwrap();
        let spec = &doc.nodes[0].desired.as_ref().unwrap().config["_chain"][0];
        assert_eq!(spec["enabled"], false);
        assert_eq!(spec["limits"], json!(limits));
        assert_eq!(doc.applied_lines[0].chain, published.chain);
    }

    #[tokio::test]
    async fn quota_reset_batch_is_atomic_and_edits_keep_each_lines_reset() {
        let directory = tempfile::tempdir().unwrap();
        let app = fleet_api::tests::app(directory.path());
        let (mut doc, _) = plan_fixture();
        for (i, node) in doc.nodes.iter_mut().enumerate() {
            node.seen = now();
            node.report.system = json!({"quota_cycle_version":if i == 0 { 1 } else { 0 }});
            let limits = &mut doc.lines[i].limits;
            limits.monthly_gib = Some(50.0);
            limits.quota_reset_at = now() + 5 + i as u64;
            doc.applied_lines[i].limits = limits.clone();
            node.desired.as_mut().unwrap().config["_chain"][0]["limits"] = json!(limits);
            limits.upload_mbps = Some(9.0); // Unpublished edit.
        }
        let old: Vec<_> = doc.lines.iter().map(|l| l.limits.quota_reset_at).collect();
        app.store.lock().unwrap().doc = doc;
        let run = |ids: &[&str], action: &str, limits: Option<Value>| operate(State(app.clone()), Json(OperationInput {
            line_ids:ids.iter().map(|id| id.to_string()).collect(), action:action.into(), limits:limits.map(|v| serde_json::from_value(v).unwrap()),
        }));
        assert!(run(&["a", "b"], "reset_quota", None).await.unwrap_err().1.contains("请先升级节点 入口 的 Agent"));
        {
            let mut store = app.store.lock().unwrap();
            assert_eq!(store.doc.lines[0].limits.quota_reset_at, old[0]);
            assert_eq!(store.doc.nodes[0].desired.as_ref().unwrap().revision, "before");
            store.doc.nodes[1].report.system["quota_cycle_version"] = json!(1);
        }
        let _ = run(&["a", "b"], "reset_quota", None).await.unwrap();
        let _ = run(&["a"], "reset_quota", None).await.unwrap();
        let stamps = {
            let store = app.store.lock().unwrap();
            let doc = &store.doc;
            let stamps: Vec<_> = doc.lines.iter().map(|l| l.limits.quota_reset_at).collect();
            assert!(stamps[0] >= old[0] + 2 && stamps[1] > old[1]);
            for (i, line) in doc.applied_lines.iter().enumerate() {
                assert_eq!(line.limits.quota_reset_at, stamps[i]);
                assert_eq!(line.limits.upload_mbps, None);
                let spec = &doc.nodes[i].desired.as_ref().unwrap().config["_chain"][0];
                assert_eq!(spec["limits"], json!(line.limits));
                assert_eq!(spec["unchanged"], "original-path");
            }
            stamps
        };
        let _ = run(&["a", "b"], "limits", Some(json!({"upload_mbps":7}))).await.unwrap();
        {
            let mut store = app.store.lock().unwrap();
            let doc = &mut store.doc;
            let update = json!({"id":"a","name":"edited","hops":doc.lines[0].hops,"limits":{"upload_mbps":8.0}});
            let saved = put_line(doc, serde_json::from_value(update).unwrap()).unwrap();
            assert_eq!(saved.limits.quota_reset_at, stamps[0]);
            for (i, line) in doc.applied_lines.iter().enumerate() {
                assert_eq!(line.limits.quota_reset_at, stamps[i]);
                assert_eq!(doc.nodes[i].desired.as_ref().unwrap().config["_chain"][0]["limits"]["quota_reset_at"], stamps[i]);
            }
        }
        let _ = run(&["a"], "limits", Some(json!({"quota_cycle":"one_time"}))).await.unwrap();
        let current = || app.store.lock().unwrap().doc.applied_lines[0].limits.clone();
        let initial_pack_reset = current().quota_reset_at;
        assert_eq!(current().quota_cycle, QuotaCycle::OneTime);
        assert!(initial_pack_reset > 0);
        let _ = run(&["a"], "reset_quota", None).await.unwrap();
        let reset = current().quota_reset_at;
        assert!(reset > initial_pack_reset);
        let _ = run(&["a", "b"], "limits", Some(json!({"download_mbps":5}))).await.unwrap();
        assert_eq!((current().quota_cycle, current().quota_reset_at), (QuotaCycle::OneTime, reset));
        let _ = run(&["a"], "limits", Some(json!({"quota_cycle":"monthly"}))).await.unwrap();
        assert_eq!((current().quota_cycle, current().quota_reset_at), (QuotaCycle::Monthly, 0));
        let _ = run(&["a"], "limits", Some(json!({"quota_cycle":"one_time"}))).await.unwrap();
        assert!(current().quota_reset_at >= now().saturating_sub(2) && current().quota_reset_at > 1, "切回一次性额度不得复用旧账本起点 1");
    }

    #[tokio::test]
    async fn finance_quote_and_cancel_preserve_deployed_controls() {
        let dir = tempfile::tempdir().unwrap();
        let app = fleet_api::tests::app(dir.path());
        let (mut doc, _) = plan_fixture();
        let key = doc.customer_plans.remove(0).key();
        let lease = doc.rentals.remove(&key).unwrap();
        doc.rentals.insert("a".into(), lease);
        let published = doc.applied_lines[0].clone();
        doc.lines[0].enabled = false;
        doc.lines[0].limits.monthly_gib = Some(42.0);
        let spec = &mut doc.nodes[0].desired.as_mut().unwrap().config["_chain"][0];
        spec["enabled"] = json!(published.enabled);
        spec["limits"] = json!(published.limits);
        app.store.lock().unwrap().doc = doc;
        let quote = RentalInput { customer_id: "customer".into(), prices: Prices { monthly: Some(1500), ..Default::default() } };
        assert_eq!(save_rental(State(app.clone()), Path("a".into()), Json(quote)).await.unwrap().0["ok"], true);
        let finance = Actor { id: "finance".into(), name: "财务".into(), role: Role::Finance };
        let Json(order) = create_order(State(app.clone()), Extension(finance.clone()), Json(input())).await.unwrap();
        assert_eq!(cancel_order(State(app.clone()), Path(order["id"].as_str().unwrap().into()), Extension(finance)).await.unwrap().0["ok"], true);
        let store = app.store.lock().unwrap();
        let spec = &store.doc.nodes[0].desired.as_ref().unwrap().config["_chain"][0];
        assert_eq!(spec["enabled"], published.enabled);
        assert_eq!(spec["limits"], json!(published.limits));
        assert_eq!(store.doc.applied_lines[0], published);
        assert_eq!(store.doc.rentals["a"].prices.monthly, Some(1500));
        assert!(store.doc.payments.is_empty());
    }

    #[test]
    fn plan_payment_updates_each_entry_without_individual_leases_or_draft_paths() {
        let (mut doc, request) = plan_fixture();
        let ledger = serde_json::to_value(&doc.customer_ledgers).unwrap();
        doc.lines[0].chain = vec!["external:draft".into()];
        doc.resources.resources.push(chain_panel::resources::Resource { id: "draft-only".into(), members: vec!["external:draft".into()], ..Default::default() });
        let receipts = renew_ordered(&mut doc, &request, 1_800_000_000, None).unwrap();
        assert_eq!(receipts.len(), 1);
        assert_eq!(receipts[0].line_id, request.line_ids[0]);
        assert_eq!(receipts[0].line_name, "共享团队套餐");
        assert!(!doc.rentals.contains_key("a") && !doc.rentals.contains_key("b"));
        for node in &doc.nodes {
            let spec = &node.desired.as_ref().unwrap().config["_chain"][0];
            assert_eq!(spec["lease"], json!(doc.rentals[&request.line_ids[0]].policy()));
            assert!(spec["resource_ids"].as_array().unwrap().contains(&json!(request.line_ids[0])));
            assert!(!spec["resource_ids"].as_array().unwrap().contains(&json!("draft-only")));
            assert_eq!(spec["unchanged"], "original-path");
        }
        assert!(!doc.lines[1].enabled);
        assert_eq!(serde_json::to_value(&doc.customer_ledgers).unwrap(), ledger);
    }

    #[test]
    fn plan_member_cannot_bypass_shared_lease_and_disabled_lines_can_retire_cleanly() {
        let (mut doc, request) = plan_fixture();
        renew_ordered(&mut doc, &request, 1_800_000_000, None).unwrap();
        let before = serde_json::to_value(&doc).unwrap();
        assert!(renew_selected(&mut doc, &input(), 1_800_000_000).is_err());
        assert!(pending_order(&mut doc, &input(), 1_800_000_000, None).is_err());
        assert!(unlimited(&mut doc, &["a".into()], 1_800_000_000).is_err());
        assert!(remove_selected(&mut doc, &["a".into()]).is_err(), "启用中的套餐线路不能直接删除");
        assert_eq!(serde_json::to_value(&doc).unwrap(), before);

        // Disabled line "b" can be deleted without deadlocking, and once "a" is disabled & removed, historical payment remains intact.
        remove_selected(&mut doc, &["b".into()]).unwrap();
        assert_eq!(doc.customer_plans[0].members[0].line_ids, vec!["a"]);
        doc.lines[0].enabled = false;
        remove_selected(&mut doc, &["a".into()]).unwrap();
        assert!(doc.customer_plans.is_empty());
        assert!(doc.rentals.is_empty());
        assert_eq!(doc.payments.len(), 1, "历史收款快照必须完整保留");
    }

    #[test]
    fn plan_refund_requires_complete_scope_and_keeps_shared_lease_and_ledger() {
        let (mut doc, request) = plan_fixture();
        let payment = renew_ordered(&mut doc, &request, 1_800_000_000, None).unwrap().remove(0);
        let lease = serde_json::to_value(&doc.rentals).unwrap();
        let ledger = serde_json::to_value(&doc.customer_ledgers).unwrap();
        let mut adjustment = refund(&payment);
        adjustment.disable_line = true;
        let admin = Actor { id: "admin".into(), name: "管理员".into(), role: Role::Admin };
        assert!(adjust_payment(&mut doc, &adjustment, 1_800_000_100, Some(&admin)).is_err());
        adjustment.expected_line_ids = Some(vec!["a".into()]);
        assert!(adjust_payment(&mut doc, &adjustment, 1_800_000_100, Some(&admin)).is_err());
        assert!(doc.lines[0].enabled);
        adjustment.expected_line_ids = Some(vec!["b".into(), "a".into()]);
        let finance = Actor { id: "finance".into(), name: "财务".into(), role: Role::Finance };
        let record = adjust_payment(&mut doc, &adjustment, 1_800_000_100, Some(&finance)).unwrap();
        assert_eq!(record.affected_line_ids, vec!["a", "b"]);
        assert!(doc.lines.iter().all(|line| !line.enabled));
        assert_eq!(serde_json::to_value(&doc.rentals).unwrap(), lease);
        assert_eq!(serde_json::to_value(&doc.customer_ledgers).unwrap(), ledger);
        assert_eq!(doc.payments[0].amount_fen, payment.amount_fen);
    }

    #[tokio::test]
    async fn first_use_day_card_order_and_exit_group_api_preserve_invariants() {
        let dir = tempfile::tempdir().unwrap();
        let app = fleet_api::tests::app(dir.path());
        let (mut doc, _) = plan_fixture();
        let key = doc.customer_plans.remove(0).key();
        let lease = doc.rentals.remove(&key).unwrap();
        doc.rentals.insert("a".into(), lease);
        doc.nodes[0].seen = now();
        doc.externals = vec![
            External { id: "e1".into(), name: "JP1".into(), url: "trojan://secret1@jp1.example:443?sni=jp1.example".into() },
            External { id: "e2".into(), name: "JP2".into(), url: "trojan://secret2@jp2.example:443?sni=jp2.example".into() },
        ];
        app.store.lock().unwrap().doc = doc;

        let finance = Actor { id: "finance".into(), name: "财务".into(), role: Role::Finance };
        let req = RenewalInput {
            request_id: "req-day-card-1".into(),
            line_ids: vec!["a".into()],
            term: "days".into(),
            custom_days: Some(7),
            activate_on_first_use: true,
            amounts: BTreeMap::from([("a".into(), 990)]),
            note: "7天预制卡".into(),
        };
        let Json(order) = create_order(State(app.clone()), Extension(finance.clone()), Json(req)).await.unwrap();
        let order_id = order["id"].as_str().unwrap().to_owned();
        // Old agent without first_use_rental_version must be rejected at confirm time!
        assert!(confirm_order(State(app.clone()), Path(order_id.clone()), Extension(finance.clone())).await.unwrap_err().1.contains("请先升级节点"));
        app.store.lock().unwrap().doc.nodes[0].report.system = json!({"first_use_rental_version": 1});
        let Json(confirmed) = confirm_order(State(app.clone()), Path(order_id), Extension(finance)).await.unwrap();
        assert_eq!(confirmed["payments"][0]["term"], "days:7");
        let nonce = {
            let mut store = app.store.lock().unwrap();
            let r = &store.doc.rentals["a"];
            assert!(r.awaiting_first_use() && r.pending_days == 7 && r.expires_at == 0);
            let spec = &store.doc.nodes[0].desired.as_ref().unwrap().config["_chain"][0];
            assert_eq!(spec["lease"]["pending_days"], 7);
            let nonce = r.activation_nonce;
            let activated_at = now() - 5;
            store.doc.nodes[0].report.traffic.insert("a".into(), Traffic {
                activated_nonce: nonce,
                activated_at,
                ..Default::default()
            });
            assert!(crate::materialize_node_first_use(&mut store.doc, 0, now()).unwrap());
            let r = &store.doc.rentals["a"];
            assert!(!r.awaiting_first_use());
            assert_eq!(r.started_at, activated_at);
            assert_eq!(r.expires_at, activated_at + 7 * 86_400);
            assert_eq!(store.doc.nodes[0].desired.as_ref().unwrap().config["_chain"][0]["lease"]["expires_at"], activated_at + 7 * 86_400);
            nonce
        };
        assert!(nonce > 0);

        // ExitGroup CRUD + resource pool split protection
        let Json(group) = crate::save_exit_group(State(app.clone()), Json(crate::ExitGroupInput {
            id: None,
            name: "日本主备组".into(),
            strategy: ExitStrategy::Failover,
            external_ids: vec!["e1".into(), "e2".into()],
            check_url: default_exit_check_url(),
            interval_secs: 180,
        })).await.unwrap();
        let gid = group["id"].as_str().unwrap().to_owned();
        // Attempting to put only e1 into a resource pool must fail because e1 & e2 share ExitGroup!
        let bad_pool = chain_panel::resources::Resource {
            id: String::new(),
            name: "Pool-Only-E1".into(),
            members: vec!["external:e1".into()],
            ..Default::default()
        };
        let split_err = edit(&app, |d| {
            d.resources.resources.push(bad_pool.clone());
            for g in d.exit_groups.iter().chain(&d.applied_exit_groups) {
                chain_panel::compiler::validate_exit_group(d, g)?;
            }
            Ok(())
        });
        assert!(split_err.is_err());
        assert_eq!(crate::remove_exit_group(State(app), Path(gid)).await.unwrap().0["ok"], true);
    }
}
