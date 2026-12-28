import { defineConfig } from 'bunup';

export default defineConfig({
    entry: 'server-manager/index.ts',
    dts: false,
    format: ['esm', 'cjs'],
    target: "browser"
})
