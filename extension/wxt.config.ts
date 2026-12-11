import { defineConfig } from 'wxt';

export default defineConfig({
  manifest: ({ browser }) => {
    const isFirefox = browser === 'firefox' || browser === 'firefox-android';
    return {
      name: 'Digital Wellbeing',
      permissions: ['tabs', 'nativeMessaging'],
      host_permissions: ['<all_urls>'],
      incognito: 'spanning',
      icons: {
        '16': 'icons/icon-16.png',
        '32': 'icons/icon-32.png',
        '48': 'icons/icon-48.png',
        '128': 'icons/icon-128.png',
      },
      action: {
        default_title: 'Digital Wellbeing — domain tracking',
        default_icon: {
          '16': 'icons/icon-16.png',
          '32': 'icons/icon-32.png',
        },
      },
      ...(isFirefox
        ? {
            browser_specific_settings: {
              gecko: { id: 'wellbeing-bridge@digital-wellbeing.khallaf.uk' },
            },
          }
        : {}),
    };
  },
});
