-- =============================================================================
-- WS1b B-L-1: snapshot the checkout currency on each payment attempt
-- Settlement compared paid amount only; a channel misconfiguration (order
-- priced in one currency, gateway charging another, same numeric amount)
-- could settle at the wrong currency. The expected currency is a
-- checkout-time fact, so it is snapshotted here next to the payable amount
-- (same rationale as the attempt table itself: live channel config may be
-- edited between checkout and callback, so settlement must never compare
-- against live config). `currency` is NULL when the driver declares none
-- (MGate without `mgate_source_currency`); settlement skips the currency
-- comparison for those attempts.
--
-- Backfill derives the currency from each channel's stored config using
-- the same per-driver key/default as `PaymentGateway::expected_currency`:
-- EPay/Alipay hardcode CNY; Stripe/BTCPay/Coinbase read `currency`
-- (default CNY); CoinPayments reads `coinpayments_currency`; MGate reads
-- `mgate_source_currency` (NULL when unset).
-- =============================================================================

ALTER TABLE v2_order_payment_attempt
    ADD COLUMN IF NOT EXISTS currency VARCHAR(8);

UPDATE v2_order_payment_attempt a
SET currency = CASE
    WHEN p.payment IN ('EPay', 'AlipayF2F') THEN 'CNY'
    WHEN p.payment IN (
        'StripeCheckout', 'Stripe', 'stripe', 'stripecheckout', 'stripecredit',
        'stripealipay', 'stripewepay', 'stripeall', 'BTCPay', 'btcpay',
        'Coinbase', 'coinbase'
    ) THEN COALESCE(UPPER(NULLIF(p.config ->> 'currency', '')), 'CNY')
    WHEN p.payment IN ('CoinPayments', 'coinpayments')
        THEN UPPER(NULLIF(p.config ->> 'coinpayments_currency', ''))
    WHEN p.payment IN ('MGate', 'mgate')
        THEN UPPER(NULLIF(p.config ->> 'mgate_source_currency', ''))
    ELSE NULL
END
FROM v2_payment p
WHERE a.payment_id = p.id
  AND a.currency IS NULL;
