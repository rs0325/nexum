const PATHS = {
  plus: "M12 5v14M5 12h14",
  trash: "M4 7h16M10 11v6M14 11v6M6 7l1 13h10l1-13M9 7V4h6v3",
  terminal: "M4 5h16v14H4zM8 10l3 2-3 2M13 15h3",
  search: "M11 18a7 7 0 1 0 0-14 7 7 0 0 0 0 14ZM20 20l-4-4",
  sidebar: "M4 5h16v14H4zM9 5v14",
  sidebarRight: "M4 5h16v14H4zM15 5v14",
  stop: "M7 7h10v10H7z",
  send: "M5 12h13M13 6l6 6-6 6",
  x: "M6 6l12 12M18 6 6 18",
  refresh: "M20 11a8 8 0 1 0-2.3 5.7M20 4v7h-7",
  branch: "M7 4v12M7 16a2 2 0 1 0 0 4 2 2 0 0 0 0-4ZM17 8a2 2 0 1 0 0-4 2 2 0 0 0 0 4ZM17 8c0 5-10 3-10 8",
  chat: "M5 5h14v10H9l-4 4z",
  server: "M4 4h16v6H4zM4 14h16v6H4zM8 7h.01M8 17h.01",
  folder: "M3 6h6l2 2h10v11H3z",
  file: "M6 3h8l4 4v14H6zM14 3v4h4",
  database: "M4 6c0-3 16-3 16 0v12c0 3-16 3-16 0zM4 6c0 3 16 3 16 0M4 12c0 3 16 3 16 0",
  inbox: "M4 13h4l2 3h4l2-3h4M4 13l2-8h12l2 8v6H4z",
  menu: "M4 7h16M4 12h16M4 17h16",
  remote: "M8 3h8v18H8zM11 18h2",
  import: "M12 4v11M7 10l5 5 5-5M5 20h14",
  info: "M12 21a9 9 0 1 0 0-18 9 9 0 0 0 0 18ZM12 11v5M12 8h.01",
  activity: "M3 12h4l3-8 4 16 3-8h4",
  update: "M12 3v10M8 9l4 4 4-4M4 14v6h16v-6",
  book: "M5 4h10a3 3 0 0 1 3 3v13H8a3 3 0 0 1-3-3zM5 17a3 3 0 0 1 3-3h10M9 8h5",
  settings:
    "M10.34 4.58 10.28 2.15h3.44l-.06 2.43L16.07 5.58l1.68-1.76 2.43 2.43-1.76 1.68L19.42 10.34l2.43-.06v3.44l-2.43-.06L18.42 16.07l1.76 1.68-2.43 2.43-1.68-1.76L13.66 19.42l.06 2.43h-3.44l.06-2.43L7.93 18.42l-1.68 1.76-2.43-2.43 1.76-1.68L4.58 13.66l-2.43.06v-3.44l2.43.06L5.58 7.93 3.82 6.25l2.43-2.43 1.68 1.76ZM15 12a3 3 0 1 1-6 0 3 3 0 0 1 6 0Z",
  project: "M12 3 3 8l9 5 9-5-9-5ZM3 13l9 5 9-5M3 18l9 5 9-5",
  mic: "M12 3a3 3 0 0 0-3 3v5a3 3 0 0 0 6 0V6a3 3 0 0 0-3-3ZM5 11a7 7 0 0 0 14 0M12 18v3M9 21h6",
  micOff: "M12 3a3 3 0 0 0-3 3v3M15 11V6a3 3 0 0 0-3-3M5 11a7 7 0 0 0 11.3 5.5M12 18v3M9 21h6M3 3l18 18",
  paperclip: "M21 11.5l-8.8 8.8a5 5 0 0 1-7.1-7.1l9.2-9.2a3.5 3.5 0 0 1 5 5l-9.2 9.2a2 2 0 0 1-2.8-2.8l8.1-8.1",
  copy: "M9 9h10v10H9zM5 15H4a1 1 0 0 1-1-1V4a1 1 0 0 1 1-1h10a1 1 0 0 1 1 1v1",
  edit: "M4 20h4l10.5-10.5a2.1 2.1 0 0 0-3-3L5 17v3zM13.5 7.5l3 3",
  check: "M5 13l4 4L19 7",
  checkCircle: "M12 21a9 9 0 1 0 0-18 9 9 0 0 0 0 18ZM8.5 12.5l2.5 2.5 5-5",
  volume: "M5 9v6h4l5 4V5L9 9H5ZM17.5 8.5a5 5 0 0 1 0 7M20 6a8.5 8.5 0 0 1 0 12",
  volumeOff: "M5 9v6h4l5 4V5L9 9H5ZM17 9l5 6M22 9l-5 6",
  github:
    "M9 19c-4 1.3-4-2-5.5-2.5M15 21v-3.5a3 3 0 0 0-.9-2.3c3-.3 6.2-1.5 6.2-6.6a5.1 5.1 0 0 0-1.4-3.6 4.8 4.8 0 0 0-.1-3.5s-1.1-.4-3.6 1.3a12.4 12.4 0 0 0-6.4 0C6.3 1.1 5.2 1.5 5.2 1.5a4.8 4.8 0 0 0-.1 3.5 5.1 5.1 0 0 0-1.4 3.6c0 5.1 3.2 6.3 6.2 6.6a3 3 0 0 0-.9 2.3V21",
  gauge: "M4 17a8 8 0 1 1 16 0M12 17l4-5M12 9v1M7 12l.8.6M17 12l-.8.6",
  winMinimize: "M5 12h14",
  winMaximize: "M5 5h14v14H5z",
  winRestore: "M7 9h10v10H7zM9 9V6h9v9h-3",
  winClose: "M6 6l12 12M18 6 6 18",
  dotsGrid:
    "M6 6h.01M12 6h.01M18 6h.01M6 12h.01M12 12h.01M18 12h.01M6 18h.01M12 18h.01M18 18h.01",
  moreHorizontal: "M6 12h.01M12 12h.01M18 12h.01",
  chevronRight: "M9 6l6 6-6 6",
  chevronDown: "M6 9l6 6 6-6",
  chevronUp: "M6 15l6-6 6 6",
  grip: "M9 6h.01M15 6h.01M9 12h.01M15 12h.01M9 18h.01M15 18h.01",
  zap: "M13 2 4 14h7l-1 8 9-12h-7l1-8z",
  image: "M4 5h16v14H4zM8.5 10a1.5 1.5 0 1 0 0-3 1.5 1.5 0 0 0 0 3ZM20 16l-5-5-4 4-2-2-5 5",
  eye: "M2 12s3.8-6 10-6 10 6 10 6-3.8 6-10 6-10-6-10-6ZM12 15a3 3 0 1 0 0-6 3 3 0 0 0 0 6Z",
  code: "M8 7l-5 5 5 5M16 7l5 5-5 5M14 4l-4 16",
  sliders: "M4 6h9M17 6h3M4 12h3M11 12h9M4 18h11M19 18h1M15 4v4M9 10v4M17 16v4",
  barChart: "M4 20h16M7 17v-5M12 17V7M17 17v-8",
  splitHorizontal: "M4 5h16v14H4zM4 12h16",
  splitVertical: "M4 5h16v14H4zM12 5v14",
  globe:
    "M12 21a9 9 0 1 0 0-18 9 9 0 0 0 0 18ZM3 12h18M12 3c2.5 2.7 3.8 5.7 3.8 9s-1.3 6.3-3.8 9M12 3c-2.5 2.7-3.8 5.7-3.8 9s1.3 6.3 3.8 9",
  externalLink: "M14 4h6v6M20 4l-9 9M18 14v6H4V6h6",
  folderOpen: "M3 19V6h6l2 2h8v3M3 19l3-8h16l-3 8z",
  download: "M12 3v12M7 10l5 5 5-5M4 15v5h16v-5",
  wrapText: "M4 6h16M4 12h13a3 3 0 0 1 0 6h-4M15 16l-2 2 2 2M4 18h5",
  keyboard: "M3 6h18v12H3zM7 10h.01M11 10h.01M15 10h.01M7 14h10",
} as const;

export type IconName = keyof typeof PATHS;

export function Icon({ name }: { name: IconName }) {
  return (
    <svg viewBox="0 0 24 24" aria-hidden="true">
      <path d={PATHS[name]} />
    </svg>
  );
}
