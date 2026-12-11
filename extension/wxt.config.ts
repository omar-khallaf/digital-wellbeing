import { defineConfig } from 'wxt';

export default defineConfig({
  manifest: ({ browser }) => {
    const isFirefox = browser === 'firefox' || browser === 'firefox-android';
    return {
      name: 'Digital Wellbeing',
      permissions: ['tabs', 'nativeMessaging'],
      host_permissions: ['<all_urls>'],
      incognito: 'spanning',
      action: { default_title: 'Digital Wellbeing — domain tracking' },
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
