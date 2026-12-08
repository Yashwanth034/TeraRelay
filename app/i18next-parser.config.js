/** @type {import('i18next-parser').UserConfig} */
export default {
  locales: ['en'],
  output: '/tmp/terarelay-i18n/$LOCALE/$NAMESPACE.json',
  input: ['src/**/*.{ts,tsx}'],
  defaultNamespace: 'translation',
  keySeparator: '.',
  namespaceSeparator: false,
  createOldCatalogs: false,
  failOnWarnings: false,
  sort: true,
  verbose: false,
};
