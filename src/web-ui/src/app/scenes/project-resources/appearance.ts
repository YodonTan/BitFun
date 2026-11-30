import type { AppearanceSurfaceDescriptor } from '@/infrastructure/appearance/types';

export const projectResourcesAppearanceDescriptor: AppearanceSurfaceDescriptor = {
  id: 'project-resources',
  parts: [
    { id: 'root' }, { id: 'identity' }, { id: 'iconEditIndicator' }, { id: 'metrics' },
    { id: 'defaults' }, { id: 'materials' }, { id: 'resourceCards' }, { id: 'resourceList' },
    { id: 'summary' }, { id: 'permissions' }, { id: 'intelligence' }, { id: 'capabilities' },
    { id: 'automation' },
    // The confirmed enable dialog this scene opens, so its own regions are styleable too.
    { id: 'intelligenceEnablePreview' }, { id: 'intelligenceEnableFailure' },
    { id: 'intelligenceEnableDetails' }, { id: 'intelligenceEnableSummary' },
    { id: 'intelligenceEnableChoices' },
  ],
};
