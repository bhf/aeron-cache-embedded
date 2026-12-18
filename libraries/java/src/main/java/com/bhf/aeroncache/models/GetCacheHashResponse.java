package com.bhf.aeroncache.models;

public class GetCacheHashResponse {
    private String cacheId;
    private String operationStatus;
    private long hash;

    public String getCacheId() { return cacheId; }
    public void setCacheId(String cacheId) { this.cacheId = cacheId; }

    public String getOperationStatus() { return operationStatus; }
    public void setOperationStatus(String operationStatus) { this.operationStatus = operationStatus; }

    public long getHash() { return hash; }
    public void setHash(long hash) { this.hash = hash; }
}
