import type { ReactNode } from 'react';

/** The page's one section heading: a title that leads directly into content. */
export function ProjectResourceSectionHeader({ title, actions }: { title: string; actions?: ReactNode }) {
  return <div className="project-resources__section-header"><h2>{title}</h2>
    {actions && <div className="project-resources__section-actions">{actions}</div>}
  </div>;
}
