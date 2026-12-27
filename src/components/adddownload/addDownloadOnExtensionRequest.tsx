import { useEffect, useState, useRef } from "react";
import { ExternalRequestMap } from "../../code/externalDownloadRequestQueue";
import { RunDownloadDialog } from "./runDownload";
import { Box, LoadingOverlay, Modal } from "@mantine/core";
import { useDownloadMetadata, useAddDownload } from "../../code/useDownloads";
import { useAppConfig } from "../../code/useAppConfig";
import { notifications } from "@mantine/notifications";
import { DownloadOptions } from "../../code/typesOfBackend";
import { joinPaths } from "../../code/utils";

interface ExtensionRequestDownloadProps {
    requestMap: ExternalRequestMap
}

export function ExtensionRequestDownload({ requestMap }: ExtensionRequestDownloadProps) {
    const config = useAppConfig();
    const { mutate: addDownload } = useAddDownload();
    const lastStartedUrl = useRef<string | null>(null);
    const [modalClosed, setModalClosed] = useState(true);

    const reqArray = Array.from(requestMap.values());
    const lastReq = reqArray[reqArray.length - 1];

    useEffect(() => {
        if (requestMap.size === 0) {
            setModalClosed(true);
            return;
        }

        if (config.auto_add_download && lastReq && lastReq.url !== lastStartedUrl.current) {
            lastStartedUrl.current = lastReq.url;
            const opts: DownloadOptions = {
                url: lastReq.url,
                filepath: joinPaths(config.default_download_path, lastReq.filename ?? "download"),
                number_of_segments: config.default_number_of_segments,
                verifier: { verifier: null },
                request_headers: lastReq.headers,
                retry_scheme: config.retry_scheme,
                id: null,
            };
            addDownload(opts);
            setModalClosed(true);
        } else {
            setModalClosed(false);
        }
    }, [requestMap, config.auto_add_download, lastReq]);
    
    const {
        data,
        isLoading,
        isError,
        error,
    } = useDownloadMetadata(lastReq?.url ?? "");

    const [headers, setHeaders] = useState(config.request_headers);
    
    useEffect(() => {
        setHeaders(lastReq?.headers ?? config.request_headers);
    }, [lastReq]);

    useEffect(() => {
        if (isError) {
            notifications.show({
                title: "Error handling download request",
                message: error?.message ?? "Unknown error",
                color: "red"
            });
            setModalClosed(true);
        }
    }, [isError, error]);

    const handleClose = () => {
        setModalClosed(true);
    };

    const open = !modalClosed && requestMap.size > 0;
    return (
        <Modal opened={open && !isError} onClose={handleClose} title="Add Download" size="lg" centered>
            <Box pos="relative" mih={100}>
                <LoadingOverlay visible={isLoading} zIndex={1000} />
                {data && !error && <RunDownloadDialog metadata={data} onSuccess={handleClose} headers={headers} setHeaders={setHeaders} />}
            </Box>
        </Modal>
    );
}