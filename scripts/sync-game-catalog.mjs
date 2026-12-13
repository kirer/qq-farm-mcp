#!/usr/bin/env node
// 从上游子模块 upstream/core/src/gameConfig/*.json 提取精简中文字典到 crates/daemon/assets/game_catalog.json
// 用法：在仓库根目录运行 `node scripts/sync-game-catalog.mjs`

import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, '..');
const cfgDir = path.join(repoRoot, 'upstream/core/src/gameConfig');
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
for (const file of ['ItemInfo.json', 'EventItems.json', 'TravelItems.json']) {
  const list = readJson(file);
  if (!Array.isArray(list)) continue;
  for (const row of list) {
    const id = Number(row?.id || 0);
    const name = String(row?.name || '').trim();
    if (id > 0 && name) items[String(id)] = name;
  }
}

const plantsBySeed = new Map();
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
      name,
      size,
      grow_secs: growSecs,
    });
    if (!items[String(seedId)]) items[String(seedId)] = `${name}种子`;
    if (fruitId > 0 && !items[String(fruitId)]) items[String(fruitId)] = name;
  }
}

const animals = [];
const ranchManual = readJson('RanchManual.json');
if (ranchManual && Array.isArray(ranchManual.animals)) {
  for (const row of ranchManual.animals) {
    const id = Number(row?.id || 0);
    const cubItemId = Number(row?.cub_item_id || id);
    const name = String(row?.name || '').trim();
    const husbandryType = row?.husbandry_type === '窝' ? 1 : 2;
    if (id <= 0 || !name) continue;
    animals.push({
      id,
      cub_item_id: cubItemId,
      name,
      husbandry_type: husbandryType,
      product_item_id: Number(row?.product_item?.id || 0),
      byproduct_item_id: Number(row?.byproduct_item?.id || 0),
    });
    if (!items[String(cubItemId)]) items[String(cubItemId)] = name;
    if (!items[String(id)]) items[String(id)] = name;
  }
}

const catalog = {
  items,
  plants: [...plantsBySeed.values()].sort((a, b) => a.seed_id - b.seed_id),
  animals: animals.sort((a, b) => a.id - b.id),
};

fs.mkdirSync(path.dirname(outFile), { recursive: true });
fs.writeFileSync(outFile, JSON.stringify(catalog));
console.log(
  `Generated ${path.relative(repoRoot, outFile)}: items=${Object.keys(items).length}, plants=${catalog.plants.length}, animals=${catalog.animals.length}, size=${(fs.statSync(outFile).size / 1024).toFixed(1)}KB`
);
