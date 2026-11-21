import { fileURLToPath, URL } from 'node:url'
import { svelte } from '@sveltejs/vite-plugin-svelte'
import tailwindcss from '@tailwindcss/vite'
import { defineConfig } from 'vite'

// `npm run dev` proxies the API to a running `lapas serve`: LAPAS_API=http://<web.listen_addr> (default: port 80)
export default defineConfig({
  plugins: [tailwindcss(), svelte()],
  resolve: { alias: { $lib: fileURLToPath(new URL('./src/lib', import.meta.url)) } },
  server: { proxy: { '/lapas.v1.Lapas': process.env.LAPAS_API ?? 'http://localhost:80' } },
})
