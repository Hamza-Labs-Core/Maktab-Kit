// SPDX-License-Identifier: MPL-2.0
// Makes maktab.ico and maktab.icns from the vector logo, each size on its own.
// Only needed when the logo changes; the results are committed.
//   npm install --prefix <folder> @resvg/resvg-js@2.6.2
//   NODE_PATH=<folder>/node_modules node suite-setup/icons/make.mjs
import { readFileSync, writeFileSync } from 'node:fs'
import { createRequire } from 'node:module'
const { Resvg } = createRequire(import.meta.url)('@resvg/resvg-js')

const here = new URL('.', import.meta.url)
const svg = readFileSync(new URL('../../ui/icons/suite/maktab.svg', here))
const render = (size) => new Resvg(svg, { fitTo: { mode: 'width', value: size } }).render()

// Windows draws the small ones from plain bitmaps everywhere; 256 is a PNG.
function bitmap(size) {
  const { pixels } = render(size)
  const mask = Math.ceil(size / 32) * 4
  const out = Buffer.alloc(40 + size * size * 4 + mask * size)
  out.writeUInt32LE(40, 0)
  out.writeInt32LE(size, 4)
  out.writeInt32LE(size * 2, 8)
  out.writeUInt16LE(1, 12)
  out.writeUInt16LE(32, 14)
  for (let y = 0; y < size; y++) {
    for (let x = 0; x < size; x++) {
      const from = (y * size + x) * 4
      const to = 40 + ((size - 1 - y) * size + x) * 4
      const alpha = pixels[from + 3]
      // The renderer's colours are premultiplied, an icon's are not.
      const plain = (c) => (alpha ? Math.min(255, Math.round((c * 255) / alpha)) : 0)
      out[to] = plain(pixels[from + 2])
      out[to + 1] = plain(pixels[from + 1])
      out[to + 2] = plain(pixels[from])
      out[to + 3] = alpha
      if (alpha < 128) out[40 + size * size * 4 + (size - 1 - y) * mask + (x >> 3)] |= 128 >> (x & 7)
    }
  }
  return out
}

const sizes = [16, 20, 24, 32, 40, 48, 64, 128, 256]
const images = sizes.map((size) => (size === 256 ? render(size).asPng() : bitmap(size)))
const header = Buffer.alloc(6 + 16 * sizes.length)
header.writeUInt16LE(1, 2)
header.writeUInt16LE(sizes.length, 4)
let offset = header.length
sizes.forEach((size, i) => {
  const at = 6 + 16 * i
  header[at] = header[at + 1] = size % 256
  header.writeUInt16LE(1, at + 4)
  header.writeUInt16LE(32, at + 6)
  header.writeUInt32LE(images[i].length, at + 8)
  header.writeUInt32LE(offset, at + 12)
  offset += images[i].length
})
writeFileSync(new URL('maktab.ico', here), Buffer.concat([header, ...images]))

const types = { icp4: 16, icp5: 32, ic11: 32, ic12: 64, ic07: 128, ic08: 256, ic13: 256, ic09: 512, ic14: 512, ic10: 1024 }
const parts = Object.entries(types).map(([type, size]) => {
  const png = render(size).asPng()
  const head = Buffer.alloc(8)
  head.write(type, 0, 'latin1')
  head.writeUInt32BE(png.length + 8, 4)
  return Buffer.concat([head, png])
})
const body = Buffer.concat(parts)
const head = Buffer.alloc(8)
head.write('icns', 0, 'latin1')
head.writeUInt32BE(body.length + 8, 4)
writeFileSync(new URL('maktab.icns', here), Buffer.concat([head, body]))
