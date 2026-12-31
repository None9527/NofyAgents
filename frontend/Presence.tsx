import { useEffect, useRef } from 'react'

const tau = 2 * Math.PI
const { sin, cos } = Math

// 每一圈纤维共享同一条空间曲线，旋转截面得到内外两层褶皱。
function weave(context: CanvasRenderingContext2D, time: number, lean: number, pulse: number) {
  const width = context.canvas.width
  context.setTransform(width / 360, 0, 0, width / 360, width / 2, context.canvas.height / 2)
  context.clearRect(-180, -140, 360, 280)
  context.rotate(-0.26 + lean * 0.14)
  const size = 1 + 0.028 * sin(time * 1.6) + pulse * 0.07
  context.scale(size * 1.12, size)
  const rows = 148
  const segments = 260
  let seed = 9011
  const noise = () => (seed = seed * 16807 % 2147483647) / 2147483647
  const ring = Array.from({length: segments}, (_, j) => {
    const u = tau * j / segments
    const twist = u * 2 + 0.72 * sin(time * 0.63) + 0.26 * sin(3 * u + time)
    const edge = 64 + 6 * cos(3 * u + time * 0.6) + 4 * sin(2 * u - time)
    const wave = 0.33 * cos(u + time * 0.63) + 0.08 * sin(4 * u - time * 0.53)
    return { x: cos(u), y: sin(u), a: cos(twist), b: sin(twist), edge, wave }
  })
  for (let i = 0; i < rows; i++) {
    const fraction = i / rows
    const turn = fraction * tau + 0.14 * sin(time * 0.7 + fraction * tau)
    const p = 34 * cos(turn)
    const q = 17 * sin(turn)
    const light = 0.5 + 0.5 * sin(turn + 1.4)
    const fuzz = i % 9 === 0 ? 34 : i % 4 === 0 ? 6 : 1.45
    const pigment = 'rgb(' + (14 + 28 * light) + ',' + (34 + 99 * light) + ',248)'
    context.strokeStyle = pigment
    context.fillStyle = pigment
    context.lineWidth = 0.64
    context.beginPath()
    context.globalAlpha = 0.40 + 0.2 * light
    for (const {x, y, a, b, edge, wave} of ring) {
      const r = edge + a * p - b * q
      const z = p * b + q * a
      const cx = x * r + z * (0.2 + lean * 0.26) + wave * 11
      const cy = y * r * 0.91 + z * (0.91 - 0.13 * cos(time * 0.9)) + wave * 44
      context.lineTo(cx, cy)
      const dot = noise() ** 3 * 1.03 + 0.34
      const spread = (noise() + noise() - 1) * fuzz
      context.fillRect(cx + spread * x, cy + (noise() - 0.5) * fuzz, dot, dot)
    }
    context.globalAlpha = fuzz < 2 ? 0.27 : 0.07
    context.stroke()
  }
}

export function Presence({ motion, compact, activity }: { motion: boolean; compact: boolean; activity: number }) {
  const ref = useRef<HTMLCanvasElement>(null)
  const target = useRef(0)
  const pulse = useRef(0)
  const phase = useRef(0)
  useEffect(() => { if (activity) pulse.current = 1 }, [activity])
  useEffect(() => {
    const canvas = ref.current!
    const context = canvas.getContext('2d')
    if (!context) return
    const reduce = matchMedia('(prefers-reduced-motion: reduce)')
    const width = 810
    canvas.width = width
    canvas.height = width * 0.75
    let request = 0
    let last = 0
    let lean = 0
    const frame = (now: number) => {
      const running = !compact && motion && !reduce.matches
      if (running) request = requestAnimationFrame(frame)
      if (now - last < 40 && last && running) return
      const step = running ? Math.min(0.08, (now - last) / 1000) : 0
      last = now
      phase.current += step * 0.66
      lean += (target.current - lean) * step * 5
      pulse.current *= Math.exp(-step * 4)
      weave(context, phase.current, lean, running ? pulse.current : 0)
    }
    const start = () => {
      cancelAnimationFrame(request)
      last = 0
      if (!document.hidden) frame(performance.now())
    }
    start()
    reduce.addEventListener('change', start)
    document.addEventListener('visibilitychange', start)
    return () => {
      cancelAnimationFrame(request)
      reduce.removeEventListener('change', start)
      document.removeEventListener('visibilitychange', start)
    }
  }, [motion, compact])
  return <canvas aria-hidden="true" ref={ref} className="presence"
    onPointerMove={event => {
      const rect = event.currentTarget.getBoundingClientRect()
      target.current = (event.clientX - rect.left) * 2 / rect.width - 1
    }} onPointerLeave={() => { target.current = 0 }} />
}
