type ArtworkLoader = () => Promise<string>;

interface ArtworkJob {
    key: string;
    generation: number;
    loader: ArtworkLoader;
    promise: Promise<string>;
    scope: string | null;
    resolve: (value: string) => void;
    reject: (reason: unknown) => void;
}

interface ArtworkEntry {
    value: string;
    bytes: number;
}

export class PosterArtworkQueue {
    private readonly cache = new Map<string, ArtworkEntry>();
    private readonly pending = new Map<string, Promise<string>>();
    private readonly generations = new Map<string, number>();
    private readonly jobs: ArtworkJob[] = [];
    private active = 0;
    private cacheBytes = 0;
    private readonly maxConcurrent: number;
    private readonly maxEntries: number;
    private readonly maxCacheBytes: number;

    constructor(maxConcurrent = 4, maxEntries = 256, maxCacheBytes = 48 * 1024 * 1024) {
        this.maxConcurrent = Math.max(1, maxConcurrent);
        this.maxEntries = Math.max(1, maxEntries);
        this.maxCacheBytes = Math.max(1, maxCacheBytes);
    }

    get(key: string, loader: ArtworkLoader, force = false, scope: string | null = null): Promise<string> {
        if (!force) {
            const cached = this.cache.get(key);
            if (cached) {
                this.cache.delete(key);
                this.cache.set(key, cached);
                return Promise.resolve(cached.value);
            }
        }

        const existing = this.pending.get(key);
        if (existing) return existing;

        let resolve!: (value: string) => void;
        let reject!: (reason: unknown) => void;
        const promise = new Promise<string>((res, rej) => {
            resolve = res;
            reject = rej;
        });

        this.pending.set(key, promise);
        this.jobs.push({
            key,
            generation: this.generations.get(key) ?? 0,
            loader,
            promise,
            scope,
            resolve,
            reject,
        });
        this.pump();
        return promise;
    }

    peek(key: string): string {
        const cached = this.cache.get(key);
        if (!cached) return '';
        this.cache.delete(key);
        this.cache.set(key, cached);
        return cached.value;
    }

    invalidate(key: string): void {
        this.generations.set(key, (this.generations.get(key) ?? 0) + 1);
        const queuedIndex = this.jobs.findIndex((job) => job.key === key);
        if (queuedIndex >= 0) {
            const [queued] = this.jobs.splice(queuedIndex, 1);
            if (this.pending.get(key) === queued.promise) this.pending.delete(key);
            queued.resolve('');
        }
        const cached = this.cache.get(key);
        if (cached) {
            this.cache.delete(key);
            this.cacheBytes -= cached.bytes;
        }
        this.pending.delete(key);
    }

    cancelQueued(scope?: string): void {
        const retained: ArtworkJob[] = [];
        for (const job of this.jobs) {
            if (scope !== undefined && job.scope !== scope) {
                retained.push(job);
                continue;
            }
            if (this.pending.get(job.key) === job.promise) {
                this.pending.delete(job.key);
            }
            job.resolve('');
        }
        this.jobs.length = 0;
        for (const job of retained) this.jobs.push(job);
    }

    cancelPending(): void {
        for (const key of this.pending.keys()) {
            this.generations.set(key, (this.generations.get(key) ?? 0) + 1);
        }
        for (const job of this.jobs.splice(0)) job.resolve('');
        this.pending.clear();
    }

    clear(): void {
        this.cancelPending();
        this.cache.clear();
        this.cacheBytes = 0;
    }

    getStats() {
        return {
            cachedEntries: this.cache.size,
            cachedBytes: this.cacheBytes,
            pending: this.pending.size,
            queued: this.jobs.length,
            active: this.active,
        };
    }

    private pump(): void {
        while (this.active < this.maxConcurrent && this.jobs.length > 0) {
            const job = this.jobs.shift()!;
            if (job.generation !== (this.generations.get(job.key) ?? 0)) {
                job.resolve('');
                continue;
            }

            this.active += 1;
            void job.loader()
                .then((value) => {
                    if (value && job.generation === (this.generations.get(job.key) ?? 0)) {
                        this.remember(job.key, value);
                    }
                    if (this.pending.get(job.key) === job.promise) {
                        this.pending.delete(job.key);
                    }
                    job.resolve(value || '');
                })
                .catch((reason) => {
                    if (this.pending.get(job.key) === job.promise) {
                        this.pending.delete(job.key);
                    }
                    job.reject(reason);
                })
                .finally(() => {
                    this.active = Math.max(0, this.active - 1);
                    this.pump();
                });
        }
    }

    private remember(key: string, value: string): void {
        const bytes = value.length * 2;
        if (bytes > this.maxCacheBytes) return;

        const previous = this.cache.get(key);
        if (previous) {
            this.cacheBytes -= previous.bytes;
            this.cache.delete(key);
        }

        this.cache.set(key, { value, bytes });
        this.cacheBytes += bytes;

        while (this.cache.size > this.maxEntries || this.cacheBytes > this.maxCacheBytes) {
            const oldestKey = this.cache.keys().next().value as string | undefined;
            if (!oldestKey) break;
            const oldest = this.cache.get(oldestKey);
            this.cache.delete(oldestKey);
            if (oldest) this.cacheBytes -= oldest.bytes;
        }
    }
}

export const posterArtworkQueue = new PosterArtworkQueue(4, 256, 48 * 1024 * 1024);
