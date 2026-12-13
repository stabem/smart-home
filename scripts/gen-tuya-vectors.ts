// Writes the byte-level reference for the Rust port of src/main/tuya/protocol.ts.
// Run: npx esbuild scripts/gen-tuya-vectors.ts --bundle --platform=node --format=cjs | node
// Keys, ids and addresses here are test values only.
import { createCipheriv, createHmac } from 'node:crypto'
import { writeFileSync } from 'node:fs'
import { decodeBroadcast, isLanIp, packFrame, udpKey, unpackFrame, type TuyaVersion } from '../src/main/tuya/protocol'

const key = Buffer.from('abcdefghijklmnop')
const nonce = Buffer.from('0102030405060708090a0b0c', 'hex')
const versions: TuyaVersion[] = ['3.3', '3.4', '3.5']
const header = (v: string): Buffer => Buffer.concat([Buffer.from(v), Buffer.alloc(12)])
const ecb = (data: Buffer, k: Buffer): Buffer => { const c = createCipheriv('aes-128-ecb', k, null); return Buffer.concat([c.update(data), c.final()]) }
const crcTable = Array.from({ length: 256 }, (_, n) => { let c = n; for (let i = 0; i < 8; i++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1; return c >>> 0 })
const crc32 = (data: Buffer): number => { let c = 0xffffffff; for (const b of data) c = crcTable[(c ^ b) & 255] ^ (c >>> 8); return (c ^ 0xffffffff) >>> 0 }
const u32 = (n: number): Buffer => { const b = Buffer.alloc(4); b.writeUInt32BE(n >>> 0); return b }
const unpack = (v: TuyaVersion, k: Buffer, frame: Buffer): { cmd?: number; payload?: string; error?: string } => {
  try { const r = unpackFrame(v, k, frame); return { cmd: r.cmd, payload: r.payload.toString('hex') } }
  catch (e) { return { error: e instanceof Error && e.message.startsWith('Invalid Tuya') || e instanceof Error && e.message.startsWith('Tuya device') ? e.message : 'other' } }
}

const plains = ['', '{"dps":{"1":true}}', '{"gwId":"light-1","devId":"light-1"}', 'x'.repeat(16), 'á'.repeat(40)]
const pack = versions.flatMap(version => [3, 5, 7, 8, 10, 13, 16, 19].flatMap(cmd => plains.map((text, index) => {
  const plain = Buffer.from(text)
  const seq = index * 1000 + cmd
  const frame = packFrame(version, key, seq, cmd, plain, nonce)
  return { version, cmd, seq, plain: plain.toString('hex'), frame: frame.toString('hex'), unpacked: unpack(version, key, frame) }
})))

// Frames as a device sends them: a zero (or non-zero) return code before the payload.
function reply55(version: '3.3' | '3.4', cmd: number, code: number, body: Buffer, withHeader: boolean): Buffer {
  const encrypted = body.length ? ecb(body, key) : Buffer.alloc(0)
  const payload = Buffer.concat([u32(code), withHeader ? header(version) : Buffer.alloc(0), encrypted])
  const trailer = version === '3.4' ? 32 : 4
  const head = Buffer.concat([u32(0x55aa), u32(9), u32(cmd), u32(payload.length + trailer + 4)])
  const signed = Buffer.concat([head, payload])
  return Buffer.concat([signed, version === '3.4' ? createHmac('sha256', key).update(signed).digest() : u32(crc32(signed)), u32(0xaa55)])
}
const replies = [
  { version: '3.3', frame: reply55('3.3', 10, 0, Buffer.from('{"dps":{"1":true,"2":50}}'), false) },
  { version: '3.3', frame: reply55('3.3', 8, 0, Buffer.from('{"dps":{"1":false}}'), true) },
  { version: '3.3', frame: reply55('3.3', 7, 0, Buffer.alloc(0), false) },
  { version: '3.3', frame: reply55('3.3', 7, 1, Buffer.from('json obj data unvalid'), false) },
  { version: '3.4', frame: reply55('3.4', 16, 0, Buffer.from('{"dps":{"20":true}}'), false) },
  { version: '3.4', frame: reply55('3.4', 13, 0, Buffer.alloc(0), false) },
  { version: '3.4', frame: reply55('3.4', 13, 1, Buffer.alloc(0), false) },
  { version: '3.5', frame: packFrame('3.5', key, 3, 16, Buffer.concat([u32(0), Buffer.from('{"data":{"dps":{"1":true}}}')]), nonce) },
  { version: '3.5', frame: Buffer.from('00006699000000000001000000100000002300000000000000000000000039c05267c3bbf116fd97ec0e3cc6e3afcd9a9ba161236800009966', 'hex'), key: '0123456789abcdef' }
].map(item => {
  const k = item.key ? Buffer.from(item.key) : key
  return { version: item.version, key: k.toString('hex'), frame: item.frame.toString('hex'), unpacked: unpack(item.version as TuyaVersion, k, item.frame) }
})

const tampered = pack.filter(item => item.plain === Buffer.from(plains[1]).toString('hex') && [7, 13].includes(item.cmd)).flatMap(item =>
  [0, 5, 22, 24, 32, item.frame.length / 2 - 5, item.frame.length / 2 - 1].map(position => {
    const frame = Buffer.from(item.frame, 'hex'); frame[position] ^= 1
    return { version: item.version, position, frame: frame.toString('hex'), unpacked: unpack(item.version, key, frame) }
  }))
const truncated = pack.slice(0, 3).map(item => { const frame = Buffer.from(item.frame, 'hex').subarray(0, -3); return { version: item.version, frame: frame.toString('hex'), unpacked: unpack(item.version, key, frame) } })

const announce = (text: string): Buffer => Buffer.from(text)
const legacy55 = (body: Buffer): Buffer => { const head = Buffer.concat([u32(0x55aa), u32(0), u32(19), u32(body.length + 8)]); const signed = Buffer.concat([head, body]); return Buffer.concat([signed, u32(crc32(signed)), u32(0xaa55)]) }
const a33 = announce('{"gwId":"light-1","ip":"192.168.15.9","version":"3.3"}')
const broadcasts = [
  announce('{"gwId":"light-1","ip":"192.168.1.20","version":"3.5"}'),
  packFrame('3.5', udpKey, 1, 19, announce('{"gwId":"light-1","ip":"192.168.1.20","version":"3.5"}'), nonce),
  ecb(a33, udpKey),
  announce('{"gwId":"light-1","ip":"203.0.113.10","version":"3.3"}'),
  packFrame('3.3', udpKey, 0, 19, a33),
  legacy55(a33),
  legacy55(Buffer.concat([u32(0), ecb(a33, udpKey)])),
  legacy55(Buffer.concat([header('3.3'), ecb(a33, udpKey)])),
  announce('{"devId":"only-dev","ip":"10.0.0.7","version":"3.4"}'),
  announce('{"gwId":"g","devId":"d","ip":"172.16.4.4","version":"9.9"}'),
  announce('{"gwId":"g","ip":"172.32.0.1"}'),
  announce('{"ip":"192.168.0.2"}'),
  announce('{"gwId":"g","ip":"192.168.0.2"}\0\0\0'),
  Buffer.concat([u32(0), announce('{"gwId":"g","ip":"192.168.0.3","version":"3.3"}')]).subarray(0),
  ecb(Buffer.concat([u32(0), announce('{"gwId":"g","ip":"192.168.0.4","version":"3.4"}')]), udpKey),
  Buffer.from('not json at all, sixteen+'), Buffer.alloc(0), Buffer.from('7b', 'hex'), Buffer.alloc(40, 7)
].map(data => ({ data: data.toString('hex'), decoded: decodeBroadcast(data) ?? null }))

const local = Buffer.from('0123456789abcdef'), remote = Buffer.from('fedcba9876543210'), sk = Buffer.from('0123456789abcdef')
const xor = Buffer.from(local.map((b, i) => b ^ remote[i]))
const raw = createCipheriv('aes-128-ecb', sk, null); raw.setAutoPadding(false)
const gcm = createCipheriv('aes-128-gcm', sk, local.subarray(0, 12))
const session = {
  key: sk.toString('hex'), localNonce: local.toString('hex'), remoteNonce: remote.toString('hex'),
  responseHmac: createHmac('sha256', sk).update(local).digest('hex'), finishHmac: createHmac('sha256', sk).update(remote).digest('hex'),
  v34: Buffer.concat([raw.update(xor), raw.final()]).toString('hex'),
  v35: Buffer.concat([gcm.update(xor), gcm.final()]).subarray(0, 16).toString('hex')
}
const lanIps = ['10.0.0.1', '172.16.0.1', '172.31.255.255', '172.32.0.1', '172.15.0.1', '192.168.15.5', '192.169.0.1', '8.8.8.8', '127.0.0.1', '192.168.1', '192.168.1.256', '::1', '', '192.168.01.1', ' 192.168.1.1']
  .map(ip => ({ ip, lan: isLanIp(ip) }))

writeFileSync('src-tauri/crates/core/tests/data/tuya_vectors.json', JSON.stringify(
  { key: key.toString('hex'), nonce: nonce.toString('hex'), udpKey: udpKey.toString('hex'), pack, replies, tampered, truncated, broadcasts, session, lanIps }, null, 1) + '\n')
