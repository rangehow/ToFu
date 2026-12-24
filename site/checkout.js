// Public verified HTTPS checkout URLs and optional direct contacts only.
// Never put private keys, merchant tokens, or license codes in site/.
//
// Recommended checkout channels (see deploy/DEPLOY_GUIDE.md):
//   - USD (Global): Merchant of Record (Creem / Lemon Squeezy / Paddle) or Stripe Payment Links
//   - CNY (China):  Verified merchant checkout (WeChat Pay / Alipay / MoR supporting Alipay)
//
// Leave any entry unset to route buyers cleanly to the direct purchase & invoice request flow.
const checkoutLinks = {
  early: {},
  monthly: {},
  annual: {},
};

// Optional public direct-purchase contact (e.g. WeCom / WeChat ID) shown in the order modal.
const directContacts = {
  wechat: '',
};
