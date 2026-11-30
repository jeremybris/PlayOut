import { defineConfig } from 'eslint/config'
import tseslint from '@electron-toolkit/eslint-config-ts'
import eslintConfigPrettier from '@electron-toolkit/eslint-config-prettier'
import eslintPluginReact from 'eslint-plugin-react'
import eslintPluginReactHooks from 'eslint-plugin-react-hooks'
import eslintPluginReactRefresh from 'eslint-plugin-react-refresh'

export default defineConfig(
  {
    ignores: [
      '**/node_modules',
      '**/dist',
      '**/out',
      'coop-helper/**',
      'ps5pkg-helper/**',
      '.claude/**',
      'metadata-relay/.wrangler/**',
      // PlayOut for Android: Gradle's output and the web bundle built into the Android project.
      'android/app/build/**',
      'android/app/src/main/assets/**',
      'android/.gradle/**'
    ]
  },
  tseslint.configs.recommended,
  eslintPluginReact.configs.flat.recommended,
  eslintPluginReact.configs.flat['jsx-runtime'],
  {
    settings: {
      react: {
        version: 'detect'
      }
    }
  },
  {
    files: ['**/*.{ts,tsx}'],
    plugins: {
      'react-hooks': eslintPluginReactHooks,
      'react-refresh': eslintPluginReactRefresh
    },
    rules: {
      ...eslintPluginReactHooks.configs.recommended.rules,
      ...eslintPluginReactRefresh.configs.vite.rules
    }
  },
  {
    // Plain Node scripts: TypeScript-only rules cannot be satisfied there.
    files: ['scripts/**/*.mjs', 'metadata-repo/scripts/**/*.mjs'],
    rules: { '@typescript-eslint/explicit-function-return-type': 'off' }
  },
  {
    // PlayOut for Android: stand-ins for Node and Electron modules, where a method that does nothing is the point.
    files: ['android/web/shims/**/*.ts', 'android/web/backend/**/*.ts'],
    rules: { '@typescript-eslint/no-empty-function': 'off' }
  },
  eslintConfigPrettier
)
