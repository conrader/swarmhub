import SwarmHubCore
import SwiftUI

/// Shared vector service logos for all 9 SwarmHub integrations, used on both macOS and iOS.
public struct SharedIntegrationLogo: View {
    public let provider: MobileIntegrationProvider
    public var size: CGFloat

    public init(provider: MobileIntegrationProvider, size: CGFloat = 44) {
        self.provider = provider
        self.size = size
    }

    public var body: some View {
        Canvas { context, canvas in
            var context = context
            context.scaleBy(x: canvas.width / 48, y: canvas.height / 48)
            switch provider {
            case .gmail: gmail(in: context)
            case .drive: drive(in: context)
            case .calendar: calendar(in: context)
            case .whatsapp: whatsapp(in: context)
            case .telegram: telegram(in: context)
            case .line: line(in: context)
            case .wechat: wechat(in: context)
            case .messenger: messenger(in: context)
            case .github: github(in: context)
            }
        }
        .frame(width: size, height: size)
        .background(.white, in: RoundedRectangle(cornerRadius: size * 0.23, style: .continuous))
        .overlay {
            RoundedRectangle(cornerRadius: size * 0.23, style: .continuous)
                .strokeBorder(.black.opacity(0.10))
        }
        .accessibilityHidden(true)
    }

    private let blue = Color(red: 0.259, green: 0.522, blue: 0.957)
    private let red = Color(red: 0.918, green: 0.263, blue: 0.208)
    private let green = Color(red: 0.204, green: 0.659, blue: 0.325)
    private let yellow = Color(red: 0.984, green: 0.737, blue: 0.016)
    private let darkRed = Color(red: 0.773, green: 0.133, blue: 0.122)
    private let darkGreen = Color(red: 0.094, green: 0.502, blue: 0.220)
    private let darkBlue = Color(red: 0.102, green: 0.451, blue: 0.910)

    private func fill(_ context: GraphicsContext, _ color: Color, _ points: [(CGFloat, CGFloat)]) {
        let path = Path { path in
            guard let start = points.first else { return }
            path.move(to: CGPoint(x: start.0, y: start.1))
            for (x, y) in points.dropFirst() { path.addLine(to: CGPoint(x: x, y: y)) }
            path.closeSubpath()
        }
        context.fill(path, with: .color(color))
    }

    /// The octocat's head: ears, face and tail inside a dark disc.
    private func github(in context: GraphicsContext) {
        let ink = Color(red: 0.141, green: 0.161, blue: 0.184)
        context.fill(Path(ellipseIn: CGRect(x: 8, y: 8, width: 32, height: 32)), with: .color(ink))
        fill(context, .white, [(15.5, 14), (21, 17), (15, 22)])
        fill(context, .white, [(32.5, 14), (27, 17), (33, 22)])
        context.fill(Path(ellipseIn: CGRect(x: 14.5, y: 16, width: 19, height: 15)), with: .color(.white))
        let body = Path(roundedRect: CGRect(x: 20, y: 28, width: 8, height: 11), cornerRadius: 2.5)
        context.fill(body, with: .color(.white))
        let tail = Path { path in
            path.move(to: CGPoint(x: 20.5, y: 35))
            path.addQuadCurve(to: CGPoint(x: 14, y: 31.5), control: CGPoint(x: 15.5, y: 36))
        }
        context.stroke(tail, with: .color(.white), style: StrokeStyle(lineWidth: 2, lineCap: .round))
    }

    private func gmail(in context: GraphicsContext) {
        fill(context, blue, [(8, 17), (14, 21), (14, 35), (9.5, 35), (8, 33.5)])
        fill(context, green, [(34, 21), (40, 17), (40, 33.5), (38.5, 35), (34, 35)])
        fill(context, red, [(14, 13.5), (24, 21), (34, 13.5), (34, 21), (24, 28.5), (14, 21)])
        fill(context, darkRed, [(8, 15), (10, 12.5), (12.5, 12.5), (14, 13.5), (14, 21), (8, 17)])
        fill(context, yellow, [(34, 13.5), (35.5, 12.5), (38, 12.5), (40, 15), (40, 17), (34, 21)])
    }

    private func drive(in context: GraphicsContext) {
        fill(context, green, [(17.8, 10), (24, 20.5), (17.7, 31), (6.2, 31)])
        fill(context, yellow, [(17.8, 10), (30.2, 10), (41.8, 31), (30.3, 31)])
        fill(context, blue, [(6.2, 31), (41.8, 31), (36.2, 40), (11.8, 40)])
        fill(context, darkGreen, [(17.8, 10), (30.2, 10), (24, 20.5)])
        fill(context, darkBlue, [(6.2, 31), (17.7, 31), (11.8, 40)])
        fill(context, red, [(30.3, 31), (41.8, 31), (36.2, 40)])
    }

    private func calendar(in context: GraphicsContext) {
        let outer = Path(roundedRect: CGRect(x: 9, y: 9, width: 30, height: 30), cornerRadius: 3)
        var clipped = context
        clipped.clip(to: outer)
        fill(clipped, darkBlue, [(9, 9), (33, 9), (33, 16), (16, 16), (16, 32), (9, 32)])
        fill(clipped, blue, [(33, 9), (39, 9), (39, 32), (32, 32), (32, 16), (33, 16)])
        fill(clipped, green, [(16, 32), (32, 32), (32, 39), (16, 39)])
        fill(clipped, darkGreen, [(9, 32), (16, 32), (16, 39), (9, 39)])
        fill(clipped, yellow, [(32, 16), (39, 16), (39, 32), (32, 32)])
        fill(clipped, red, [(32, 32), (39, 32), (32, 39)])
        let numerals = Path { path in
            path.move(to: CGPoint(x: 18.5, y: 21))
            path.addQuadCurve(to: CGPoint(x: 23, y: 22), control: CGPoint(x: 22.5, y: 18.5))
            path.addQuadCurve(to: CGPoint(x: 21, y: 23.8), control: CGPoint(x: 23.1, y: 23.4))
            path.addQuadCurve(to: CGPoint(x: 23.4, y: 25.9), control: CGPoint(x: 23.5, y: 24))
            path.addQuadCurve(to: CGPoint(x: 18.4, y: 27.1), control: CGPoint(x: 23.2, y: 29.5))
            path.move(to: CGPoint(x: 25.5, y: 21.7))
            path.addLine(to: CGPoint(x: 28, y: 20))
            path.addLine(to: CGPoint(x: 28, y: 28))
        }
        context.stroke(numerals, with: .color(darkBlue), style: StrokeStyle(lineWidth: 1.65, lineCap: .round, lineJoin: .round))
    }

    private func whatsapp(in context: GraphicsContext) {
        let whatsappGreen = Color(red: 37.0 / 255, green: 211.0 / 255, blue: 102.0 / 255)
        context.fill(Path(ellipseIn: CGRect(x: 8, y: 8, width: 32, height: 32)), with: .color(whatsappGreen))
        fill(context, whatsappGreen, [(11, 29), (7.5, 40.5), (20, 37)])
        let handset = Path { path in
            path.move(to: CGPoint(x: 18, y: 15.5))
            path.addQuadCurve(to: CGPoint(x: 15.5, y: 21), control: CGPoint(x: 14.5, y: 16.5))
            path.addQuadCurve(to: CGPoint(x: 27, y: 32.2), control: CGPoint(x: 18.1, y: 28.9))
            path.addQuadCurve(to: CGPoint(x: 32.9, y: 29), control: CGPoint(x: 32, y: 34))
            path.addQuadCurve(to: CGPoint(x: 28.4, y: 25.7), control: CGPoint(x: 33.1, y: 27.9))
            path.addQuadCurve(to: CGPoint(x: 25.7, y: 27.5), control: CGPoint(x: 27.5, y: 25.2))
            path.addQuadCurve(to: CGPoint(x: 20.1, y: 22.2), control: CGPoint(x: 22.2, y: 26.4))
            path.addQuadCurve(to: CGPoint(x: 21.4, y: 19.8), control: CGPoint(x: 21.8, y: 21))
            path.addQuadCurve(to: CGPoint(x: 19.5, y: 15.7), control: CGPoint(x: 20.5, y: 17.3))
            path.addQuadCurve(to: CGPoint(x: 18, y: 15.5), control: CGPoint(x: 19, y: 15.2))
            path.closeSubpath()
        }
        context.fill(handset, with: .color(.white))
    }

    private func telegram(in context: GraphicsContext) {
        let telegramBlue = Color(red: 34.0 / 255, green: 158.0 / 255, blue: 217.0 / 255)
        context.fill(Path(ellipseIn: CGRect(x: 8, y: 8, width: 32, height: 32)), with: .color(telegramBlue))
        fill(context, .white, [
            (33.2, 16.4), (13.8, 24.1), (20.1, 26.5), (30.3, 19.6),
            (22.2, 27.9), (21.8, 32.8), (25.3, 29.7), (29.8, 33.1),
        ])
    }

    private func line(in context: GraphicsContext) {
        let lineGreen = Color(red: 6.0 / 255, green: 199.0 / 255, blue: 85.0 / 255)
        context.fill(Path(ellipseIn: CGRect(x: 7, y: 9, width: 34, height: 27)), with: .color(lineGreen))
        fill(context, lineGreen, [(21.5, 33), (22, 40), (31, 33)])
        context.draw(
            Text("LINE")
                .font(.system(size: 10, weight: .heavy, design: .rounded))
                .foregroundStyle(.white),
            at: CGPoint(x: 24, y: 22.5)
        )
    }

    private func wechat(in context: GraphicsContext) {
        let wechatGreen = Color(red: 7.0 / 255, green: 193.0 / 255, blue: 96.0 / 255)
        context.fill(Path(ellipseIn: CGRect(x: 7, y: 10, width: 24, height: 20)), with: .color(wechatGreen))
        fill(context, wechatGreen, [(11, 27), (9, 33), (17, 29)])
        context.fill(Path(ellipseIn: CGRect(x: 13.5, y: 16.5, width: 2.8, height: 2.8)), with: .color(.white))
        context.fill(Path(ellipseIn: CGRect(x: 21.5, y: 16.5, width: 2.8, height: 2.8)), with: .color(.white))

        context.fill(Path(ellipseIn: CGRect(x: 18.5, y: 19.5, width: 22.5, height: 18.5)), with: .color(.white))
        context.fill(Path(ellipseIn: CGRect(x: 19.8, y: 20.8, width: 20, height: 16)), with: .color(wechatGreen))
        fill(context, wechatGreen, [(31, 35.5), (38, 39.5), (36.5, 33.5)])
        context.fill(Path(ellipseIn: CGRect(x: 25.5, y: 26.2, width: 2.3, height: 2.3)), with: .color(.white))
        context.fill(Path(ellipseIn: CGRect(x: 32.2, y: 26.2, width: 2.3, height: 2.3)), with: .color(.white))
    }

    private func messenger(in context: GraphicsContext) {
        let gradient = Gradient(colors: [
            Color(red: 0.0 / 255, green: 153.0 / 255, blue: 255.0 / 255),
            Color(red: 160.0 / 255, green: 51.0 / 255, blue: 255.0 / 255),
            Color(red: 255.0 / 255, green: 82.0 / 255, blue: 128.0 / 255),
        ])
        let shading = GraphicsContext.Shading.linearGradient(
            gradient,
            startPoint: CGPoint(x: 10, y: 38),
            endPoint: CGPoint(x: 38, y: 10)
        )
        context.fill(Path(ellipseIn: CGRect(x: 8, y: 8, width: 32, height: 30)), with: shading)
        let tail = Path { path in
            path.move(to: CGPoint(x: 13.5, y: 33.5))
            path.addLine(to: CGPoint(x: 12.2, y: 40.5))
            path.addLine(to: CGPoint(x: 20.5, y: 36.8))
            path.closeSubpath()
        }
        context.fill(tail, with: shading)
        fill(context, .white, [
            (14.8, 26.2), (21.4, 18.4), (25.1, 21.8), (32.8, 17.8), (26.4, 25.8), (22.7, 22.3),
        ])
    }
}
