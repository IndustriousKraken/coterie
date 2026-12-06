-- Stripe refuses a Checkout session whose return address is not a full
-- URL. Migration 029 seeded '/payment/success' and '/payment/cancel',
-- which are neither full URLs nor pages this application serves, so a
-- signup checkout on an instance that never changed them failed. Blank
-- means "use the portal's own payment pages".
UPDATE app_settings
SET value = ''
WHERE key IN ('stripe.success_url', 'stripe.cancel_url')
  AND value NOT LIKE 'http://%'
  AND value NOT LIKE 'https://%';
