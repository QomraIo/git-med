import { defineConfig } from 'astro/config';
import starlight from '@astrojs/starlight';

export default defineConfig({
  site: 'https://qomraio.github.io',
  base: '/git-med',

  integrations: [
    starlight({
      title: 'git-med',
      description: 'Distributed Version Control for Medical Imaging Datasets',
      social: [
        {
          label: 'GitHub',
          icon: 'github',
          href: 'https://github.com/QomraIo/git-med',
        },
      ],
      sidebar: [
        {
          label: 'Getting Started',
          items: [
            { label: 'Overview & Quickstart', slug: 'getting-started' },
            { label: 'Tutorial: Auth0 + AWS S3', slug: 'auth0-s3-tutorial' },
            { label: 'Authentication & RBAC', slug: 'authentication' },
          ],
        },
        {
          label: 'CLI Commands Reference',
          items: [{ autogenerate: { directory: 'commands' } }],
        },
        {
          label: 'SMART Standard (v0.1.0-rc)',
          items: [
            { label: 'Overview & Philosophy', slug: 'smart' },
            { label: '5-Minute Quickstart', slug: 'smart/quickstart' },
            { label: '6-Level Hierarchy & Sources', slug: 'smart/hierarchy' },
            { label: 'Metadata, Sidecars & Relations', slug: 'smart/relations-and-metadata' },
            { label: 'Segmentation & Harmonization', slug: 'smart/segmentation-and-harmonization' },
            { label: 'Formats, DICOM & git-med', slug: 'smart/formats-and-dicom' },
            { label: 'Formal Specification (v0.1.0-rc)', slug: 'smart/specification' },
          ],
        },
        {
          label: 'Medical Imaging Data',
          items: [
            { label: 'DICOM Tag Rules', slug: 'dcm_tags_rules' },
          ],
        },
      ],
      customCss: ['./src/styles/smart.css'],
    }),
  ],
});
