"""Service-specific gRPC readiness for the parser and tender bridge."""
import os

import grpc
from grpc_health.v1 import health_pb2, health_pb2_grpc
from grpc_health.v1.health import HealthServicer

PARSER = "docreader.DocReader"
TENDER = "docreader.TenderBridge"


def _check_tender():
    from docreader.jobs.healthcheck import _check_database
    from docreader.jobs.settings import Settings

    if not os.environ.get("GRPC_AUTH_TOKEN", "").strip():
        raise RuntimeError("tender bridge requires authentication")
    _check_database(Settings.from_env().dsn)


class DocReaderHealth(HealthServicer):
    def __init__(self):
        super().__init__()
        self.set(PARSER, health_pb2.HealthCheckResponse.SERVING)

    def Check(self, request, context):
        if request.service != TENDER:
            return super().Check(request, context)
        try:
            _check_tender()
        except Exception:
            return health_pb2.HealthCheckResponse(status=health_pb2.HealthCheckResponse.NOT_SERVING)
        return health_pb2.HealthCheckResponse(status=health_pb2.HealthCheckResponse.SERVING)


def main():
    from docreader.config import CONFIG

    with grpc.insecure_channel(f"127.0.0.1:{CONFIG.grpc_port}") as channel:
        check = health_pb2_grpc.HealthStub(channel).Check
        for service in (PARSER, TENDER):
            try:
                response = check(health_pb2.HealthCheckRequest(service=service), timeout=2)
            except grpc.RpcError:
                return 1
            if response.status != health_pb2.HealthCheckResponse.SERVING:
                return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
