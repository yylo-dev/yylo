import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';
import fs from 'fs-extra';
import path from 'node:path';
import os from 'node:os';

// Helper to import ServiceInstaller with a mocked homedir pointing at a temp workspace
const loadInstallerWithTempHome = async (homeDir: string) => {
  vi.doMock('node:os', () => ({
    homedir: () => homeDir,
    default: { homedir: () => homeDir },
  }));
  const mod = await import('../service-installer.js');
  return mod.ServiceInstaller;
};

describe('ServiceInstaller', () => {
  let tempHome: string;

  beforeEach(async () => {
    tempHome = await fs.mkdtemp(path.join(os.tmpdir(), 'svc-installer-'));
    process.env.HOME = tempHome;
    process.env.USERPROFILE = tempHome;
    vi.resetModules();
  });

  afterEach(async () => {
    await fs.remove(tempHome);
    vi.restoreAllMocks();
    vi.resetModules();
  });

  it('installs all required services and flags missing shared scripts for update', async () => {
    const ServiceInstaller = await loadInstallerWithTempHome(tempHome);

    // Use a copied package services directory that does not live under /src/ to avoid dev-only update behavior
    const packageServicesDir = path.join(tempHome, 'package-services');
    const sourceServicesDir = path.join(process.cwd(), 'src', 'templates', 'services');
    await fs.copy(sourceServicesDir, packageServicesDir);

    const packageSpy = vi
      .spyOn(ServiceInstaller as any, 'getPackageServicesDir')
      .mockReturnValue(packageServicesDir);

    await ServiceInstaller.install(true);

    const servicesDir = ServiceInstaller.getServicesDir();
    const codexPath = path.join(servicesDir, 'codex.py');
    const claudePath = path.join(servicesDir, 'claude.py');
    const piPath = path.join(servicesDir, 'pi.py');
    const antigravityPath = path.join(servicesDir, 'antigravity.py');
    const environmentBoundaryPath = path.join(servicesDir, 'environment_boundary.py');

    expect(await fs.pathExists(codexPath)).toBe(true);
    expect(await fs.pathExists(claudePath)).toBe(true);
    expect(await fs.pathExists(piPath)).toBe(true);
    expect(await fs.pathExists(antigravityPath)).toBe(true);
    expect(await fs.pathExists(environmentBoundaryPath)).toBe(true);

    // With all scripts present and matching package contents, no update should be needed
    expect(await ServiceInstaller.needsUpdate()).toBe(false);

    // Removing the shared provider dependency should trigger an update requirement.
    await fs.remove(environmentBoundaryPath);
    expect(await ServiceInstaller.needsUpdate()).toBe(true);

    packageSpy.mockRestore();
  });

  it('fails install when package services are missing required scripts', async () => {
    const ServiceInstaller = await loadInstallerWithTempHome(tempHome);

    const incompletePackageDir = path.join(tempHome, 'package-services-missing');
    await fs.ensureDir(incompletePackageDir);
    await fs.writeFile(path.join(incompletePackageDir, 'codex.py'), '# codex');
    await fs.writeFile(path.join(incompletePackageDir, 'claude.py'), '# claude');
    await fs.writeFile(path.join(incompletePackageDir, 'pi.py'), '# pi');

    const packageSpy = vi
      .spyOn(ServiceInstaller as any, 'getPackageServicesDir')
      .mockReturnValue(incompletePackageDir);

    await expect(ServiceInstaller.install(true)).rejects.toThrow(
      /missing required service scripts/i,
    );

    packageSpy.mockRestore();
  });
});
