export interface NativeBridge {
  call(method: string, args: unknown[]): Promise<unknown>;
}

export declare function createBridge(): NativeBridge;