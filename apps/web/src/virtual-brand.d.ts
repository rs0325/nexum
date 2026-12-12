declare module "virtual:nexum-brand" {
  const brand: {
    appName: string;
    daemonName: string;
    cliName: string;
    repoUrl: string;
    defaultDaemonPort: number;
    version: string;
  };
  export default brand;
}
