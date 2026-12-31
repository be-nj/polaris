// Stands in for a server which speaks the ListenBrainz protocol. Everything it was sent can
// be read back from /received/<key>. It accepts keys starting with `valid-`.
import { createServer } from "node:http";

const received = new Map();

createServer(async (request, response) => {
	const answer = (status, body) => {
		response.writeHead(status, { "Content-Type": "application/json" });
		response.end(JSON.stringify(body));
	};
	const key = request.headers.authorization?.replace("Token ", "") ?? "";
	const isValid = key.startsWith("valid-");

	if (request.url === "/1/validate-token") {
		return answer(200, { code: 200, valid: isValid });
	}
	if (request.url === "/1/submit-listens" && request.method === "POST") {
		if (!isValid) {
			return answer(401, { code: 401, error: "Invalid authorization token." });
		}
		let body = "";
		for await (const chunk of request) {
			body += chunk;
		}
		received.set(key, [...(received.get(key) ?? []), JSON.parse(body)]);
		return answer(200, { status: "ok" });
	}
	if (request.url.startsWith("/received/")) {
		return answer(200, received.get(request.url.slice("/received/".length)) ?? []);
	}
	return answer(404, { code: 404, error: "Not found" });
}).listen(8100, "0.0.0.0");
