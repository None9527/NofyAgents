import { defineConfig } from 'vite'

const upstream = process.env.NOFY_UPSTREAM || process.env.NOFYD_URL || 'http://127.0.0.1:7331'
const envToken = process.env.NOFYD_TOKEN?.trim() || ''

export default defineConfig({
  server: {
    host: '127.0.0.1',
    port: 5196,
    strictPort: true,
    proxy: {
      '/api': {
        target: upstream,
        changeOrigin: true,
        timeout: 0,
        proxyTimeout: 0,
        configure(proxy) {
          if (!envToken) return
          proxy.on('proxyReq', proxyReq => {
            if (!proxyReq.getHeader('authorization')) {
              proxyReq.setHeader('authorization', `Bearer ${envToken}`)
            }
          })
        },
      },
      '/local': {
        target: upstream,
        changeOrigin: true,
      },
      '/healthz': {
        target: upstream,
        changeOrigin: true,
      },
    },
  },
})
