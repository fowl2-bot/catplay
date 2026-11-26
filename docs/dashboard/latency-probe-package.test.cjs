const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const crypto = require('node:crypto');
const {execFileSync, spawnSync} = require('node:child_process');
const {brotliDecompressSync, gunzipSync} = require('node:zlib');
const pack = path.join(__dirname, 'scripts/package-latency-probe.mjs');
const digest = bytes => crypto.createHash('sha256').update(bytes).digest('hex');

test('isolated optional probe bundle is deterministic and all variants match reviewed source', t => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(),'catplay-latency-pack-'));
  t.after(() => fs.rmSync(tmp,{recursive:true,force:true}));
  const a = path.join(tmp,'a'), b = path.join(tmp,'b');
  for(const dir of [a,b]) execFileSync(process.execPath,[pack,dir]);
  const names=fs.readdirSync(a).sort();
  assert.equal(names.length,10);
  for(const name of names) assert.deepEqual(fs.readFileSync(path.join(a,name)),fs.readFileSync(path.join(b,name)));
  const manifest=JSON.parse(fs.readFileSync(path.join(a,'latency-probe-manifest.json')));
  assert.equal(manifest.version,1);
  assert.deepEqual(Object.keys(manifest.assets).sort(),['/tools/latency-route-probe.css','/tools/latency-route-probe.html','/tools/latency-route-probe.js']);
  for(const [route,row] of Object.entries(manifest.assets)){
    const name=path.basename(route);
    const original=fs.readFileSync(path.join(__dirname,'tools',name));
    for(const [encoding,extension,decompress] of [['identity','',x=>x],['br','.br',brotliDecompressSync],['gzip','.gz',gunzipSync]]){
      const bytes=fs.readFileSync(path.join(a,name+extension));
      assert.equal(bytes.length,row[encoding].size);
      assert.equal(digest(bytes),row[encoding].sha256);
      assert.deepEqual(decompress(bytes),original);
    }
  }
  const html=fs.readFileSync(path.join(a,'latency-route-probe.html'),'utf8');
  assert.match(html,/connect-src 'none'/);
  assert.match(html,/raw HTTP dongle IP is not a secure microphone origin/);
  assert.doesNotMatch(html,/https?:\/\//);
  // Refuse pre-existing output directories, even when files already match.
  assert.notEqual(spawnSync(process.execPath,[pack,a]).status,0);
  assert.equal(fs.readdirSync(a).length,10);
});
