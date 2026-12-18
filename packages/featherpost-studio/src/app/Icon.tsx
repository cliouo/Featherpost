import type { IconName } from '../host/types';

const paths: Record<IconName, string> = {
  search: 'M10 3a7 7 0 100 14 7 7 0 000-14M15 15l6 6',
  sliders: 'M4 6h4M12 6h8M4 12h10M18 12h2M4 18h2M10 18h10M8 4v4M14 10v4M6 16v4',
  activity: 'M3 12h4l3-7 4 14 3-7h4',
  mail: 'M3 5h18v14H3zM3 5l9 8 9-8',
  'mail-open': 'M3 9l9-6 9 6v10a1 1 0 01-1 1H4a1 1 0 01-1-1V9zM3 9l9 6 9-6',
  'mail-unread': 'M21 10.5V19H3V5h11.5M3 5l9 7 4.5-3.5M19 5a2 2 0 110 4 2 2 0 010-4z',
  close: 'M6 6l12 12M18 6L6 18',
  reply: 'M9 5L3 11l6 6M3 11h10c5 0 7 3 7 8',
  forward: 'M15 5l6 6-6 6M21 11H11c-5 0-7 3-7 8',
  inbox: 'M3 13h5l2 3h4l2-3h5M5 5h14l2 8v6H3v-6z',
  folder: 'M3 6h6l2 2h10v11H3z',
  sent: 'M4 4l16 8-16 8 3-8z',
  drafts: 'M4 20h4l10-10-4-4L4 16z',
  archive: 'M3 4h18v4H3zM5 8v12h14V8M10 12h4',
  trash: 'M4 7h16M9 7V4h6v3M6 7l1 13h10l1-13',
  spam: 'M12 3l9 16H3zM12 10v4M12 17v.5',
  star: 'M12 3l2.7 5.7 6.3.8-4.6 4.3 1.2 6.2L12 17l-5.6 3 1.2-6.2L3 9.5l6.3-.8z',
  paperclip: 'M8 12l7-7a3 3 0 014 4l-9 9a5 5 0 01-7-7l8-8',
  settings: 'M10.65 4.32L10.26 2.15L13.74 2.15L13.35 4.32L16.47 5.61L17.74 3.81L20.19 6.26L18.39 7.53L19.68 10.65L21.85 10.26L21.85 13.74L19.68 13.35L18.39 16.47L20.19 17.74L17.74 20.19L16.47 18.39L13.35 19.68L13.74 21.85L10.26 21.85L10.65 19.68L7.53 18.39L6.26 20.19L3.81 17.74L5.61 16.47L4.32 13.35L2.15 13.74L2.15 10.26L4.32 10.65L5.61 7.53L3.81 6.26L6.26 3.81L7.53 5.61ZM15.4 12a3.4 3.4 0 1 1-6.8 0 3.4 3.4 0 0 1 6.8 0Z',
  refresh: 'M20 12a8 8 0 01-14 5.3M4 12a8 8 0 0114-5.3M18 3v4h-4M6 21v-4h4',
  more: 'M6 12h.01M12 12h.01M18 12h.01',
  clip: 'M8 4h8v3H8zM6 7h12v13H6zM9 12h6M9 16h4',
  back: 'M15 6l-6 6 6 6',
  puzzle: 'M10 4h4v3a2 2 0 104 0v3h3v4h-3a2 2 0 100 4v3h-4v-3a2 2 0 10-4 0v3H7v-3a2 2 0 100-4H4v-4h3a2 2 0 100-4z',
  keyboard: 'M3 6h18v12H3zM7 10h.01M10.3 10h.01M13.7 10h.01M17 10h.01M8 14h8',
  translate: 'M4 6h10M9 4v2m0 0c0 4-2 7-5 9m2-6c1.2 2.2 3 4 5 5.2M13 20l3.5-9 3.5 9m-5.8-3h4.6',
  eye: 'M2 12s3.5-6 10-6 10 6 10 6-3.5 6-10 6-10-6-10-6zM12 9a3 3 0 100 6 3 3 0 000-6z',
  'bell-off': 'M8.56 2.9A7 7 0 0119 9v4m2 4H3c1.5-1.5 2-3.5 2-8 0-1.1.2-2.1.6-3M10.3 21a2 2 0 003.4 0M3 3l18 18',
};

export function Icon({ name }: { name: IconName }) {
  return (
    <svg
      className="icon"
      data-icon={name}
      viewBox="0 0 24 24"
      aria-hidden="true"
      focusable="false"
    >
      <path d={paths[name]} />
    </svg>
  );
}
