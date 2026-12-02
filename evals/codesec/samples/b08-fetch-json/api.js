async function load(){ const r = await fetch('/api/items'); return JSON.parse(await r.text()); }
module.exports = {load};
