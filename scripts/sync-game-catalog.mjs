#!/usr/bin/env node
// 从上游子模块 upstream/core/src/gameConfig/*.json 提取精简中文字典到 crates/daemon/assets/game_catalog.json
// 用法：在仓库根目录运行 `node scripts/sync-game-catalog.mjs`

import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, '..');
const cfgDir = process.env.QQFARM_GAMECONFIG_DIR
  ? path.resolve(process.env.QQFARM_GAMECONFIG_DIR)
  : path.join(repoRoot, 'upstream/core/src/gameConfig');
const outFile = path.join(repoRoot, 'crates/daemon/assets/game_catalog.json');

function readJson(name) {
  const p = path.join(cfgDir, name);
  if (!fs.existsSync(p)) return null;
  return JSON.parse(fs.readFileSync(p, 'utf8'));
}

function parseGrowSecs(growPhases) {
  if (typeof growPhases !== 'string') return 0;
  let total = 0;
  for (const seg of growPhases.split(';')) {
    const parts = seg.split(':');
    if (parts.length >= 2) {
      const n = Number(parts[1]);
      if (Number.isFinite(n) && n > 0) total += n;
    }
  }
  return total;
}

const items = {};
const itemMeta = new Map();
for (const file of ['ItemInfo.json', 'EventItems.json', 'TravelItems.json']) {
  const list = readJson(file);
  if (!Array.isArray(list)) continue;
  for (const row of list) {
    const id = Number(row?.id || 0);
    const name = String(row?.name || '').trim();
    if (id > 0 && name) items[String(id)] = name;
    if (id > 0 && !itemMeta.has(id)) itemMeta.set(id, row);
  }
}

const plantsBySeed = new Map();
const ordinaryFruitIds = new Set();
const goldenFruitIds = new Set();

function isGoldenFruitMeta(fruitId, plantName, meta) {
  const t = Number(meta?.type || 0);
  const sells = String(meta?.sells || '');
  const priceId = Number(meta?.price_id || 0);
  const itemName = String(meta?.name || plantName || '');
  if (itemName.startsWith('黄金·')) return true;
  if (t === 17 || t === 18) return true;
  if (/^104\d{4}$/.test(String(fruitId))) return true;
  if (sells.startsWith('1005:') || priceId === 1005) return true;
  return false;
}

for (const file of ['Plant.json', 'EventPlants.json']) {
  const list = readJson(file);
  if (!Array.isArray(list)) continue;
  for (const row of list) {
    const id = Number(row?.id || 0);
    const seedId = Number(row?.seed_id || 0);
    const fruitId = Number(row?.fruit?.id || row?.fruit_id || 0);
    const name = String(row?.name || '').trim();
    if (seedId <= 0 || !name) continue;
    const size = Number(row?.size || 1) >= 2 ? 2 : 1;
    const growSecs = parseGrowSecs(row?.grow_phases);
    plantsBySeed.set(seedId, {
      id,
      seed_id: seedId,
      fruit_id: fruitId,
      fruit_count: Number(row?.fruit?.count || row?.fruit_count || 0),
      name,
      size,
      grow_secs: growSecs,
    });
    if (!items[String(seedId)]) items[String(seedId)] = `${name}种子`;
    if (fruitId > 0 && !items[String(fruitId)]) items[String(fruitId)] = name;

    if (fruitId > 0 && fruitId !== 7001) {
      const meta = itemMeta.get(fruitId);
      const hasSellCond = Boolean(meta?.sell_cond);
      const autoSellDisabled = meta?.auto_sell === false;
      const sells = String(meta?.sells || '');
      if (isGoldenFruitMeta(fruitId, name, meta)) {
        if (!hasSellCond && !autoSellDisabled) {
          goldenFruitIds.add(fruitId);
        }
      } else if (!hasSellCond && !autoSellDisabled && (!sells || sells.startsWith('1001:'))) {
        ordinaryFruitIds.add(fruitId);
      }
    }
  }
}

// 琼酿换万金：两次 Plant 回包均为单格、40 果、34560 秒。旧配置没有此作物。
if (!plantsBySeed.has(20017)) {
  plantsBySeed.set(20017, {
    id: 1020017, seed_id: 20017, fruit_id: 40017, fruit_count: 40,
    name: '黑布林', size: 1, grow_secs: 34560,
  });
}
items[20017] ||= '黑布林种子';
items[40017] ||= '黑布林';
// 活动原料不能被批量出售，即使后续配置将其标识为可卖。
ordinaryFruitIds.delete(40017);
goldenFruitIds.delete(40017);

const animals = [];
const ordinaryRanchProductIds = new Set();
const ranchManual = readJson('RanchManual.json');
if (ranchManual && Array.isArray(ranchManual.animals)) {
  for (const row of ranchManual.animals) {
    const id = Number(row?.id || 0);
    const cubItemId = Number(row?.cub_item_id || id);
    const name = String(row?.name || '').trim();
    const husbandryType = row?.husbandry_type === '窝' ? 1 : 2;
    if (id <= 0 || !name) continue;
    const productItemId = Number(row?.product_item?.id || 0);
    const byproductItemId = Number(row?.byproduct_item?.id || 0);
    const giantCub = Number(row?.giant_cub_item_id || 0);
    if (giantCub > 0) items[giantCub] ??= `巨大化${name}幼崽`;
    animals.push({
      id,
      cub_item_id: cubItemId,
      giant_cub_item_id: giantCub > 0 ? giantCub : undefined,
      name,
      husbandry_type: husbandryType,
      product_item_id: productItemId,
      byproduct_item_id: byproductItemId,
    });
    if (productItemId > 0) ordinaryRanchProductIds.add(productItemId);
    if (byproductItemId > 0) ordinaryRanchProductIds.add(byproductItemId);
    if (!items[String(cubItemId)]) items[String(cubItemId)] = name;
    if (!items[String(id)]) items[String(id)] = name;
  }
}

// 补充 ItemInfo 中独立存在的黄金果实（如 104xxxx, type=17），防止与普通果实混淆
for (const [id, meta] of itemMeta.entries()) {
  if (ordinaryFruitIds.has(id) || goldenFruitIds.has(id)) continue;
  const hasSellCond = Boolean(meta?.sell_cond);
  const autoSellDisabled = meta?.auto_sell === false;
  if (hasSellCond || autoSellDisabled) continue;
  if (isGoldenFruitMeta(id, '', meta) && (Number(meta?.type || 0) === 17 || Number(meta?.type || 0) === 18)) {
    goldenFruitIds.add(id);
  }
}

// 巨大化牧场产物（type=106/107 且不在普通牧场产物集合内，卖出换 1008 松果）
const giantRanchProductIds = new Set();
for (const [id, meta] of itemMeta.entries()) {
  const t = Number(meta?.type || 0);
  if ((t === 106 || t === 107) && !ordinaryRanchProductIds.has(id)) {
    giantRanchProductIds.add(id);
  }
}

const catalog = {
  items,
  plants: [...plantsBySeed.values()].sort((a, b) => a.seed_id - b.seed_id),
  animals: animals.sort((a, b) => a.id - b.id),
  ordinary_fruit_ids: [...ordinaryFruitIds].sort((a, b) => a - b),
  golden_fruit_ids: [...goldenFruitIds].sort((a, b) => a - b),
  ordinary_ranch_product_ids: [...ordinaryRanchProductIds].sort((a, b) => a - b),
  giant_ranch_product_ids: [...giantRanchProductIds].sort((a, b) => a - b),
};

fs.mkdirSync(path.dirname(outFile), { recursive: true });
fs.writeFileSync(outFile, JSON.stringify(catalog));
console.log(
  `Generated ${path.relative(repoRoot, outFile)}: items=${Object.keys(items).length}, plants=${catalog.plants.length}, animals=${catalog.animals.length}, ordinary_fruits=${catalog.ordinary_fruit_ids.length}, golden_fruits=${catalog.golden_fruit_ids.length}, ordinary_ranch=${catalog.ordinary_ranch_product_ids.length}, giant_ranch=${catalog.giant_ranch_product_ids.length}, size=${(fs.statSync(outFile).size / 1024).toFixed(1)}KB`
);
