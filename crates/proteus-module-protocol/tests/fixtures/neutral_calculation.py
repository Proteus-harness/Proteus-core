"""Inert native worker for an unregistered-by-name calculation family."""
import json
import sys

_, marker, feature = sys.argv
with open(marker, "a", encoding="utf-8") as evidence:
    print("started", file=evidence)
    evidence.flush()
    for line in sys.stdin:
        frame = json.loads(line)
        method = frame["method"]
        params = frame["params"]
        if method == "initialize":
            assert params["protocol_version"] == "proteus.component/v1"
            descriptor, = params["exports"]
            assert descriptor["host_features"] == ["typed_sums"]
            result = {
                "protocol_version": "proteus.component/v1",
                "component_id": params["component_id"],
                "exports": [
                    {
                        "slot": descriptor["slot"],
                        "module_id": descriptor["module_id"],
                        "contract_version": descriptor["contract_version"],
                        "composition": descriptor["composition"],
                        "module_features": ["typed_sums"] if feature == "yes" else [],
                        "config_schema": None,
                    },
                ],
            }
        elif method == "calculation.aggregate":
            assert params["export"] == {"slot": "calculations", "module_id": "fixture"}
            values = params["params"]["values"]
            assert all(type(value) is int for value in values)
            print("dispatch", file=evidence)
            evidence.flush()
            result = {"count": len(values), "sum": sum(values)}
        else:
            raise ValueError("unexpected method")
        print(json.dumps({"jsonrpc": "2.0", "id": frame["id"], "result": result}), flush=True)
