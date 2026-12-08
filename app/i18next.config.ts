import { defineConfig } from 'i18next-cli';

export default defineConfig({
  locales: ['en'],
  extract: {
    input: ['src/**/*.{ts,tsx}'],
    output: '/tmp/terarelay-i18n/{{language}}/{{namespace}}.json',
    defaultNS: 'translation',
    keySeparator: '.',
    nsSeparator: false,
    sort: true,
    functions: ['t', '*.t'],
    transComponents: ['Trans'],
  },
});
