import { invoke } from "@tauri-apps/api/core"
import z from "zod"
import {
    DownloadDataMap,
    DownloadDataMapSchema,
    DownloadInfo,
    DownloadInfoSchema,
    DownloadStatusMapSchema,
    DownloadStatusMap,
    DownloadStatusSchema,
    DownloadStatus,
    ManagerApiErrorSchema,
    DownloadInfoGetApiErrorSchema,
    RequestHeaders,
    DataSerializationApiErrorSchema,
    DownloadOptions,
    DownloadOptionsSchema,
    Config,
    ConfigSchema,
} from "./typesOfBackend"

/**
 * Gets the current config directly from the backend via getConfigFile().
 */
async function getCurrentConfig(): Promise<Config> {
    const { fetchConfigFile } = await import("./defaults");
    return await fetchConfigFile();
}

export async function setConfigFile(config: Config): Promise<void> {
    const parsed = await ConfigSchema.parseAsync(config);
    await invoke("set_config_file", { config: parsed });
}

export async function addDownload(opts: DownloadOptions): Promise<string> {
    try {
        const parsed = await DownloadOptionsSchema.parseAsync(opts)
        const idMaybe = await invoke("add_download", {
            opts: parsed,
        })
        const id = await z.string().parseAsync(idMaybe)
        return id
    }
    catch (err) {
        throw ManagerApiErrorSchema.parse(err)
    }
}

export async function openFile(): Promise<string | null> {
    const pickedMaybe = await invoke("open_file")
    const picked = await z.string().nullable().parseAsync(pickedMaybe)
    return picked
}

export async function getStatus(): Promise<DownloadStatusMap> {
    try {
        const statusMaybe = await invoke("get_status")
        return await DownloadStatusMapSchema.parseAsync(statusMaybe)
    }
    catch (err) {
        console.error(err)
        throw ManagerApiErrorSchema.parse(err)
    }
}

export async function getDownloadMetadata(url: string, requestHeaders?: RequestHeaders): Promise<DownloadInfo> {
    try {
        // Get current config if no headers provided
        let headers = requestHeaders;
        if (!headers) {
            const config = await getCurrentConfig();
            headers = config.request_headers;
        }
        const infoMaybe = await invoke("get_download_metadata", {
            url: url,
            requestHeaders: headers
        })
        const info = await DownloadInfoSchema.parseAsync(infoMaybe)
        return info
    }
    catch (err) {
        console.error(err)
        throw DownloadInfoGetApiErrorSchema.parse(err)
    }
}


export async function pause(id: string): Promise<void> {
    console.log("Pausing download with id:", id)
    try {
        await invoke("pause", {
            id: id
        })
        console.log("Paused download with id:", id)
    }
    catch (err) {
        console.error("Error pausing download with id:", id, err)
        throw ManagerApiErrorSchema.parse(err)
    }
}
export async function resume(id: string): Promise<void> {
    try {
        await invoke("resume", {
            id: id
        })
    }
    catch (err) {
        throw ManagerApiErrorSchema.parse(err)
    }
}

export async function retryDownload(id: string): Promise<string> {
    try {
        const idMaybe = await invoke("retry_download", {
            id: id,
        })
        return await z.string().parseAsync(idMaybe)
    }
    catch (err) {
        throw ManagerApiErrorSchema.parse(err)
    }
}
export async function getData(): Promise<DownloadDataMap> {
    try {
        const res = await invoke("get_data")
        const parsed = await DownloadDataMapSchema.parseAsync(res)
        return parsed
    }
    catch (err) {
        throw ManagerApiErrorSchema.parse(err)
    }
}

export async function getItemStatus(id: string): Promise<DownloadStatus> {
    try {
        const res = await invoke("get_item_status", {
            id: id
        })
        return await DownloadStatusSchema.parseAsync(res)
    }
    catch (err) {
        throw ManagerApiErrorSchema.parse(err)
    }
}

export async function saveSession(): Promise<void> {
    try {
        await invoke("save_session")
    }
    catch (err) {
        throw DataSerializationApiErrorSchema.parse(err)
    }
}

export async function deleteDownload(id: string): Promise<void> {
    try {
        await invoke("delete_download", {
            id: id,
        })
    }
    catch (err) {
        throw ManagerApiErrorSchema.parse(err)
    }
}

export async function stopDownload(id: string): Promise<void> {
    try {
        await invoke("stop_download", {
            id: id,
        })
    }
    catch (err) {
        throw ManagerApiErrorSchema.parse(err)
    }

}

export async function setDownloadBandwidthLimit(id: string, bytesPerSec: number | null): Promise<void> {
    try {
        await invoke("set_download_bandwidth_limit", {
            id: id,
            bytes_per_sec: bytesPerSec,
        })
    }
    catch (err) {
        throw ManagerApiErrorSchema.parse(err)
    }

}